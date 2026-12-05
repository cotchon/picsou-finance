"""Synthetic answers only: no value here comes from a real account."""

import unittest
from decimal import Decimal

import accounts_parser as ap


def ok(data):
    return {"commun": {"statut": "OK"}, "donnees": data}


def item(number="000 1", product="COMPTE_COURANT", life=False, role="TITULAIRE", closed=False):
    return {"numeroCompteFormate": number, "labelToDisplay": "Compte test", "produit": product,
            "assuranceVie": life, "groupeRoleDTO": role, "ferme": closed, "idTechnique": "t-" + number, "id": "p-" + number,
            "soldes": {"soldeActuel": Decimal("10.50"), "devise": "EUR"}}


def listing(*items):
    return ok({"syntheseParGroupeProduit": [{"prestations": list(items)}]})


def support(code, value, quantity="2", price="50"):
    return {"codePlacement": code, "libelleSupport": "Support " + code, "montantDetenu": value,
            "nombrePart": Decimal(quantity), "coursDuPlacement": price}


def contract(total, *supports):
    return ok({"mntNonFormatter": Decimal(total), "montantTotalVersementTTC": Decimal("900"),
               "montantTotalRachatTTC": Decimal("0"), "actifs": [{"supportList": list(supports)}]})


def performance(*lines):
    return ok({"montantPlusMoinsValue": Decimal("100"), "listePerformancePlacements": [
        {"codePlacement": c, "prixDeRevient": Decimal(p), "montantPlusMoinsValue": Decimal(g)}
        for c, p, g in lines]})


class Accounts(unittest.TestCase):
    def test_kinds_roles_and_closed_accounts(self):
        got = ap.parse_accounts(listing(
            item("000 1"), item("2", "LIVRETA"), item("3", "LDD", role="REPRESENTATION"),
            item("4", "ASSURANCE_VIE_X", life=True), item("5", "NEW_THING"), item("6", closed=True)))
        self.assertEqual([a.number for a in got], ["0001", "2", "3", "4", "5"])
        self.assertEqual([a.kind for a in got], ["CHECKING", "LIVRET_A", "LDDS", "ASSURANCE_VIE", None])
        self.assertEqual([a.represented for a in got], [False, False, True, False, False])

    def test_refusals(self):
        for document in ({"commun": {"statut": "NOK"}}, listing(), listing({"ferme": False}), None):
            with self.assertRaises(ap.FormatChanged):
                ap.parse_accounts(document)


class Life(unittest.TestCase):
    def test_unit_cost_total_cost_and_disagreement(self):
        got = ap.parse_life_contract(
            contract("1000", support("A", "400,00"),
                     support("B", "400,00"), support("C", "200,00")),
            performance(("A", "150", "100"), ("B", "300", "100"), ("C", "7", "100")))
        self.assertEqual([p.cost for p in got.positions], [Decimal("300"), Decimal("300"), None])
        self.assertEqual([p.gain for p in got.positions], [Decimal("100"), Decimal("100"), None])

    def test_french_numbers(self):
        self.assertEqual(ap.number("1 234,56"), Decimal("1234.56"))
        for bad in ("", "abc", None, True, "NaN"):
            with self.assertRaises(ap.FormatChanged):
                ap.number(bad)

    def test_money_without_units_is_held_in_euros(self):
        parsed = ap.parse_life_contract(
            contract("1100", support("EURO", "1000", quantity="0", price=None),
                     support("UC", "100")),
            performance())
        euro = parsed.positions[0]
        self.assertEqual((euro.quantity, euro.price, euro.value),
                         (Decimal("1000"), Decimal(1), Decimal("1000")))

    def test_supports_must_add_up(self):
        with self.assertRaises(ap.FormatChanged):
            ap.parse_life_contract(contract("999", support("A", "400,00")), performance())


if __name__ == "__main__":
    unittest.main()
