"""Local live check: you sign in from your own terminal and compare with the bank's pages.

Amounts and names are printed on your screen only. /out/diag.json holds no value of yours.
"""

import asyncio
import getpass
import json
import re
import sys

from playwright.async_api import async_playwright

import accounts_parser as ap
import legacy_pages as lp
from client import ContractNotOnline, SgSession


async def read(session, diag):
    accounts = ap.parse_accounts(await session.accounts())
    print(f"\n{len(accounts)} comptes lus :\n")
    for a in accounts:
        owner = "  [en représentation]" if a.represented else ""
        print(f"- {a.label} | {a.kind or 'type non pris en charge'} | …{a.number[-4:]} | "
              f"{a.balance:.2f} {a.currency}{owner}")
        diag.append({"product": a.product, "kind": a.kind, "represented": a.represented})
    for index, a in enumerate(accounts):
        if a.kind != "ASSURANCE_VIE":
            continue
        entry = {"contract": index, "represented": a.represented}
        diag.append(entry)
        print(f"\nAssurance vie …{a.number[-4:]}")
        try:
            try:
                life = ap.parse_life_contract(*await session.life_contract(a.technical_id))
                positions = life.positions
                entry.update(source="json", balance_matches_list=abs(a.balance - life.value) < 1)
                print(f"  valeur {life.value:.2f} | versements {life.paid_in} | rachats {life.withdrawn} | "
                      f"plus-value {life.gain}")
            except ContractNotOnline:
                positions = lp.parse_supports(await session.older_supports(a.prestation_id), a.balance)
                entry.update(source="older pages")
                print(f"  valeur {a.balance:.2f} (lue sur l'ancienne version du site)")
        except Exception as error:
            entry["error"] = describe(error)
            print(f"  lecture impossible : {describe(error)}")
            continue
        entry.update(positions=len(positions), with_cost=sum(p.cost is not None for p in positions))
        show(positions)
    for index, a in enumerate(accounts):
        if a.kind != "COMPTE_TITRES":
            continue
        entry = {"securities": index}
        diag.append(entry)
        print(f"\nCompte-titres …{a.number[-4:]} : {a.balance:.2f} {a.currency}")
        try:
            positions = lp.parse_securities(await session.securities(a.prestation_id), a.balance)
        except Exception as error:
            entry["error"] = describe(error)
            print(f"  lecture impossible : {describe(error)}")
            continue
        entry["positions"] = len(positions)
        if not positions:
            print("  aucune ligne de titres")
        show(positions)


def describe(error) -> str:
    """Only our own messages are shown: a browser error can quote what was typed."""
    own = type(error).__module__ in ("client", "accounts_parser", "legacy_pages", "virtual_pad")
    return f"{type(error).__name__}: {error}" if own else type(error).__name__


def show(positions):
    for p in positions:
        average = f"{p.cost / p.quantity:.4f}" if p.cost is not None and p.quantity else "inconnu"
        print(f"  · {p.name} | {p.quantity} parts | cours {p.price} | valeur {p.value:.2f} | "
              f"prix moyen {average} | plus-value {'inconnue' if p.gain is None else p.gain}")


async def main():
    identifier = getpass.getpass("Identifiant client SG (8 chiffres, saisie masquée) : ").strip()
    code = getpass.getpass("Code secret (6 chiffres, saisie masquée) : ").strip()
    diag = []
    async with async_playwright() as p:
        browser = await p.chromium.launch(headless=True)
        context = await browser.new_context(locale="fr-FR", viewport={"width": 1280, "height": 900})
        session = SgSession(await context.new_page())
        try:
            print("Connexion…")
            if await session.sign_in(identifier, code):
                print("Validez la connexion dans votre application SG (5 minutes maximum)…")
                for _ in range(100):
                    if await session.validated():
                        break
                    await asyncio.sleep(3)
                else:
                    raise SystemExit("Pas de validation reçue.")
            await session.open_space()
            await read(session, diag)
        except SystemExit:
            raise
        except Exception as error:
            text = describe(error)
            diag.append({"stopped": text})
            print(f"Arrêt : {text}. Si la banque a refusé le code, ne relancez pas.")
        finally:
            with open("/out/diag.json", "w") as f:
                json.dump(diag, f, indent=1)
            await browser.close()


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
