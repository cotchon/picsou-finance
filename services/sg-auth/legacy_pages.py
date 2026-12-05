"""The two pages of the older site that no JSON interface replaces: the supports of the
contracts the new interface refuses, and the lines of a securities account.

The page script only copies cell texts; every decision is taken (and tested) in Python.
"""

import re
import unicodedata

from accounts_parser import TOLERANCE_PER_LINE, FormatChanged, Position, number

SUPPORTS_JS = r"""() => {
  const text = e => (e ? e.textContent : '').replace(/\s+/g, ' ').trim();
  const table = document.querySelector('table.net2g_asv_tableau');
  if (!table) return null;
  const pages = document.querySelector('[id="a9_asv_nbPages"], [name$="nbPages"]');
  return {
    pages: pages ? pages.value : '',
    headers: [...table.querySelectorAll('tr.net2g_asv_tableau_entete > td')].map(text),
    rows: [...table.querySelectorAll('tr[class*="net2g_asv_tableau_ligne_"]')].map(row => {
      const cells = [...row.children].filter(c => c.tagName === 'TD');
      const first = cells[0];
      const name = first && first.querySelector('a span, span');
      const own = name ? [...name.childNodes].filter(n => n.nodeType === 3).map(n => n.textContent).join(' ') : '';
      const link = first && first.querySelector('a[href]');
      return { name: own.replace(/\s+/g, ' ').trim(), details: text(first),
               link: link ? link.getAttribute('href') : '', cells: cells.slice(1).map(text) };
    }),
  };
}"""

SECURITIES_JS = r"""() => {
  const text = e => (e ? e.textContent : '').replace(/\s+/g, ' ').trim();
  const form = [...document.querySelectorAll('table')].filter(t =>
    [...t.querySelectorAll(':scope > tbody > tr:first-child > td, :scope > tr:first-child > td')]
      .some(td => text(td) === 'Quantité'));
  if (form.length !== 1) return null;
  const rows = [...form[0].rows];
  const message = text(form[0].querySelector('td.MessErreur'));
  const pager = [...document.querySelectorAll('td.TabTit1l')].map(td => text(td.parentElement)).join(' ');
  return {
    headers: [...rows[0].cells].map(text),
    message, pager,
    rows: rows.slice(1).filter(r => !r.querySelector('td.MessErreur')).map(r => ({
      line: [...r.cells].some(c => c.classList.contains('TabCelLeft') && !c.hasAttribute('colspan')),
      titles: r.cells[0] ? [r.cells[0], ...r.cells[0].querySelectorAll('[title]')]
        .map(e => e.getAttribute('title') || '').join(' ') : '',
      cells: [...r.cells].map(text),
    })),
  };
}"""

NO_SECURITIES = "PAS DE VALEURS DETENUES"
ISIN = re.compile(r"(?<![A-Z0-9])[A-Z]{2}[A-Z0-9]{9}\d(?![A-Z0-9])")


def _plain(text: str) -> str:
    folded = unicodedata.normalize("NFKD", text)
    return "".join(c for c in folded if not unicodedata.combining(c)).lower()


def _columns(headers: list[str], wanted: dict[str, str]) -> dict[str, int]:
    found = {}
    for key, prefix in wanted.items():
        hits = [i for i, h in enumerate(headers) if _plain(h).startswith(prefix)]
        if len(hits) != 1:
            raise FormatChanged(f"missing column: {key}")
        found[key] = hits[0]
    return found


def isin_in(*texts: str) -> str | None:
    """The one valid ISIN (check digit included) the texts carry, else None."""
    found = {m for t in texts for m in ISIN.findall(t) if _isin_valid(m)}
    return found.pop() if len(found) == 1 else None


def _isin_valid(code: str) -> bool:
    digits = "".join(str(int(c, 36)) for c in code)
    total = 0
    for i, c in enumerate(reversed(digits)):
        n = int(c) * (2 if i % 2 else 1)
        total += n // 10 + n % 10
    return total % 10 == 0


def _check_sum(positions: list[Position], balance, what: str) -> list[Position]:
    if abs(sum(p.value for p in positions) - balance) > max(TOLERANCE_PER_LINE * len(positions), 1):
        raise FormatChanged(f"the {what} do not add up to the account")
    return positions


def parse_supports(table, balance) -> list[Position]:
    if not table or not table.get("rows"):
        raise FormatChanged("no supports table")
    if str(table.get("pages", "")).strip() not in ("", "0", "1"):
        raise FormatChanged("supports spread over several pages")
    # the name column's cells are read apart, so the others shift by one
    at = _columns(table["headers"], {"quantity": "nombre", "price": "valeur", "value": "capital"})
    positions = []
    for row in table["rows"]:
        cells = row["cells"]
        if len(cells) != len(table["headers"]) - 1 or not row["name"]:
            raise FormatChanged("unrecognised support line")
        amount = lambda text: number(text.replace("EUR", ""))
        value = amount(cells[at["value"] - 1])
        raw_quantity, raw_price = cells[at["quantity"] - 1], cells[at["price"] - 1]
        # a euro fund has neither units nor a unit value: it is held in euros
        euro_fund = not raw_quantity.strip("- ") and not raw_price.strip("- ")
        quantity = value if euro_fund else amount(raw_quantity)
        price = number(1) if euro_fund else amount(raw_price)
        code = isin_in(row["details"], row["link"]) or "".join(_plain(row["name"]).split()).upper()[:40]
        positions.append(Position(code, row["name"], quantity, price, value, None, None))
    if len({p.code for p in positions}) != len(positions):
        raise FormatChanged("repeated supports")
    return _check_sum(positions, balance, "supports")


def parse_securities(table, balance) -> list[Position]:
    """The lines of a securities account. Never checked against a real account holding any."""
    if not table:
        raise FormatChanged("no securities table")
    if re.search(r"\b1\s*/\s*([2-9]|\d{2,})\b", table.get("pager", "")):
        raise FormatChanged("securities spread over several pages")
    if NO_SECURITIES in table.get("message", "").upper():
        if abs(balance) >= 1:
            raise FormatChanged("no line although the account is not empty")
        return []
    if table.get("message"):
        raise FormatChanged("unrecognised securities message")
    at = _columns(table["headers"], {"name": "valeur", "quantity": "quantite", "price": "cours",
                                     "value": "evaluation"})
    positions = []
    for row in table["rows"]:
        if not row["line"]:
            continue
        cells = row["cells"]
        if len(cells) != len(table["headers"]):
            raise FormatChanged("unrecognised securities line")
        amount = lambda key: number(cells[at[key]].replace("EUR", ""))
        name = cells[at["name"]]
        code = isin_in(row["titles"], name)
        if code is None:
            raise FormatChanged("securities line without an ISIN")
        positions.append(Position(code, name, amount("quantity"), amount("price"), amount("value"), None, None))
    if not positions:
        raise FormatChanged("no securities line and no empty-account message")
    return _check_sum(positions, balance, "securities")
