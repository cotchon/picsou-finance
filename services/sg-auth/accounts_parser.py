"""Turns Société Générale's JSON answers into accounts and life-insurance positions.

Anything that does not look as expected raises: a partial read must never replace a good one.
"""

from dataclasses import dataclass
from decimal import Decimal, InvalidOperation

# The bank's own product codes. A product missing here is reported, never guessed.
PRODUCTS = {
    "COMPTE_COURANT": "CHECKING",
    "LIVRETA": "LIVRET_A",
    "LDD": "LDDS",
    "LEP": "LEP",
    "COMPTE_TITRE_GENERAL": "COMPTE_TITRES",
}
# Accounts the member reaches as someone else's legal representative: imported, and flagged.
REPRESENTATION = "REPRESENTATION"
TOLERANCE_PER_LINE = Decimal("0.05")


class FormatChanged(Exception):
    """The bank answered something this parser does not understand."""


@dataclass(frozen=True)
class Account:
    number: str
    label: str
    product: str
    kind: str | None
    balance: Decimal
    currency: str
    represented: bool
    technical_id: str
    prestation_id: str


@dataclass(frozen=True)
class Position:
    code: str
    name: str
    quantity: Decimal
    price: Decimal
    value: Decimal
    cost: Decimal | None
    gain: Decimal | None


@dataclass(frozen=True)
class LifeContract:
    value: Decimal
    paid_in: Decimal | None
    withdrawn: Decimal | None
    gain: Decimal | None
    positions: list[Position]


def answer(document) -> dict:
    """The data of a successful answer."""
    try:
        status = str(document["commun"]["statut"]).lower()
        data = document["donnees"] if status == "ok" else None
    except (KeyError, TypeError):
        raise FormatChanged("unrecognised answer") from None
    if not isinstance(data, dict):
        raise FormatChanged("the bank did not answer with data")
    return data


def number(value) -> Decimal:
    """A JSON number, or the bank's French text form ("1 234,56")."""
    if isinstance(value, bool) or value is None:
        raise FormatChanged("missing number")
    text = str(value)
    if isinstance(value, str):
        text = "".join(c for c in text if not c.isspace() and c not in "€%")
        text = text.replace(",", ".")
    try:
        parsed = Decimal(text)
    except InvalidOperation:
        raise FormatChanged("unreadable number") from None
    if not parsed.is_finite():
        raise FormatChanged("unreadable number")
    return parsed


def parse_accounts(document) -> list[Account]:
    data = answer(document)
    accounts: dict[str, Account] = {}
    try:
        for group in data["syntheseParGroupeProduit"]:
            for item in group["prestations"]:
                if item["ferme"]:
                    continue
                product = str(item["produit"])
                kind = "ASSURANCE_VIE" if item["assuranceVie"] else PRODUCTS.get(product)
                account = Account(
                    number="".join(str(item["numeroCompteFormate"]).split()),
                    label=str(item["labelToDisplay"]).strip(),
                    product=product,
                    kind=kind,
                    balance=number(item["soldes"]["soldeActuel"]),
                    currency=str(item["soldes"]["devise"]),
                    represented=item["groupeRoleDTO"] == REPRESENTATION,
                    technical_id=str(item["idTechnique"]),
                    prestation_id=str(item["id"]),
                )
                if not account.number or not account.technical_id:
                    raise FormatChanged("account without identifier")
                if account.number in accounts and accounts[account.number] != account:
                    raise FormatChanged("two different accounts share a number")
                accounts[account.number] = account
    except (KeyError, TypeError):
        raise FormatChanged("unrecognised account list") from None
    if not accounts:
        raise FormatChanged("empty account list")
    return list(accounts.values())


def cost_of(raw: Decimal, quantity: Decimal, value: Decimal, gain: Decimal) -> Decimal | None:
    """`prixDeRevient` is read as a unit price or as the line's total, whichever agrees with
    the bank's own gain. Neither agreeing means no cost rather than a wrong one."""
    expected = value - gain
    slack = max(TOLERANCE_PER_LINE, abs(expected) * Decimal("0.005"))
    for total in (raw * quantity, raw):
        if abs(total - expected) <= slack:
            return expected
    return None


def parse_life_contract(contract_document, performance_document) -> LifeContract:
    contract = answer(contract_document)
    performance = answer(performance_document)
    try:
        gains = {str(p["codePlacement"]): p for p in performance["listePerformancePlacements"]}
        positions = []
        for pocket in contract["actifs"]:
            for support in pocket["supportList"]:
                code = str(support["codePlacement"])
                value = number(support["montantDetenu"])
                quantity = number(support["nombrePart"])
                price = number(support["coursDuPlacement"]) if quantity else None
                if not quantity and value:
                    # money without units (a euro fund): held in euros, as on the older pages
                    quantity, price = value, Decimal(1)
                elif price is None:
                    price = Decimal(0)
                perf = gains.get(code)
                cost = gain = None
                if perf is not None:
                    reported = number(perf["montantPlusMoinsValue"])
                    cost = cost_of(number(perf["prixDeRevient"]), quantity, value, reported)
                    gain = reported if cost is not None else None
                positions.append(Position(
                    code=code,
                    name=str(support["libelleSupport"]).strip(),
                    quantity=quantity,
                    price=price,
                    value=value,
                    cost=cost,
                    gain=gain,
                ))
        total = number(contract["mntNonFormatter"])
        paid_in = contract.get("montantTotalVersementTTC")
        withdrawn = contract.get("montantTotalRachatTTC")
        overall = performance.get("montantPlusMoinsValue")
    except (KeyError, TypeError):
        raise FormatChanged("unrecognised life-insurance contract") from None
    if not positions or len({p.code for p in positions}) != len(positions):
        raise FormatChanged("missing or repeated supports")
    if abs(sum(p.value for p in positions) - total) > TOLERANCE_PER_LINE * len(positions):
        raise FormatChanged("the supports do not add up to the contract")
    return LifeContract(
        value=total,
        paid_in=None if paid_in is None else number(paid_in),
        withdrawn=None if withdrawn is None else number(withdrawn),
        gain=None if overall is None else number(overall),
        positions=positions,
    )
