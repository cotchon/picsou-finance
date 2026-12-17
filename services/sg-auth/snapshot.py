"""Reads every account of a signed-in session into the shape the backend imports.

If an investment account's detail page (life-insurance supports or securities lines) is
unavailable, that account is still returned with its balance from the account list and
``snapshotComplete: False`` so the backend keeps its existing holdings and still syncs the
other accounts. Products Picsou does not import are listed apart.
"""

import logging
from decimal import Decimal

import accounts_parser as ap
import legacy_pages as lp
from client import BankError, ContractNotOnline

log = logging.getLogger("sg-auth")


def _position(p: ap.Position) -> dict:
    isin = p.code if lp.isin_in(p.code) == p.code else None
    return {
        "code": p.code,
        "isin": isin,
        "label": p.name,
        "quantity": str(p.quantity),
        "value": str(p.value),
        "pnl": None if p.gain is None else str(p.gain),
    }


async def _life(session, account: ap.Account) -> tuple[list[ap.Position], Decimal | None]:
    """The supports and, when the bank states it, the contract's own gain."""
    try:
        contract = ap.parse_life_contract(*await session.life_contract(account.technical_id))
    except ContractNotOnline:
        table = await session.older_supports(account.prestation_id)
        return lp.parse_supports(table, account.balance), None
    if abs(contract.value - account.balance) > max(1, abs(account.balance) / 100):
        raise ap.FormatChanged("the contract and the account list disagree")
    return contract.positions, contract.gain


async def read(session) -> dict:
    accounts, unsupported = [], []
    for account in ap.parse_accounts(await session.accounts()):
        external_id = "sg_" + account.number
        if account.kind is None:
            unsupported.append({"externalId": external_id, "familyCode": account.product[:60]})
            continue
        positions = gain = None
        snapshot_complete = True
        if account.kind == "ASSURANCE_VIE":
            try:
                lines, gain = await _life(session, account)
                positions = [_position(p) for p in lines]
            except (ap.FormatChanged, BankError) as exc:
                log.warning(
                    "SG supports unavailable external_id=%s reason=%s",
                    external_id,
                    exc,
                )
                snapshot_complete = False
        elif account.kind == "COMPTE_TITRES":
            try:
                table = await session.securities(account.prestation_id)
                positions = [_position(p) for p in lp.parse_securities(table, account.balance)]
            except (ap.FormatChanged, BankError) as exc:
                log.warning(
                    "SG securities unavailable external_id=%s reason=%s",
                    external_id,
                    exc,
                )
                snapshot_complete = False
        name = account.label[:180]
        accounts.append({
            "externalId": external_id,
            "kind": account.kind,
            "name": f"{name} (représentation)" if account.represented else name,
            "balance": str(account.balance),
            "currency": account.currency,
            "gain": None if gain is None else str(gain),
            "positions": positions,
            "snapshotComplete": snapshot_complete,
        })
    if not accounts:
        raise ap.FormatChanged("no account Picsou can import")
    log.info("SG snapshot accounts=%d unsupported=%d", len(accounts), len(unsupported))
    return {"accounts": accounts, "unsupported": unsupported}
