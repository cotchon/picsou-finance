"""Synthetic tables only."""

import unittest
from decimal import Decimal

import legacy_pages as lp
from accounts_parser import FormatChanged

SUPPORT_HEADERS = ["Support", "Nombre d'UC/parts", "Valeur de l'UC/part*", "Capital"]
LINE_HEADERS = ["Valeur", "Quantité", "Négociable Comptant", "Négociable RD", "Cours", "Date", "Evaluation", ""]
ISIN = "FR0000120271"


def supports(*rows, pages="1"):
    return {"pages": pages, "headers": SUPPORT_HEADERS, "rows": [
        {"name": n, "details": d, "link": "", "cells": c} for n, d, c in rows]}


EURO = ("FONDS TEST EUROS", "FONDS EN EUROS", ["", "", "+ 100,00 EUR"])
UNIT = ("UC TEST", "Code ISIN : " + ISIN, ["2,5", "40,00 EUR", "100,00 EUR"])


def securities(rows=(), message="", pager=""):
    return {"headers": LINE_HEADERS, "message": message, "pager": pager, "rows": list(rows)}


LINE = {"line": True, "titles": ISIN + " TEST", "cells": [
    "TEST SA", "4", "4", "0", "25,00", "01/02/2026", "100,00", ""]}


class Supports(unittest.TestCase):
    def test_euro_fund_and_unit(self):
        euro, unit = lp.parse_supports(supports(EURO, UNIT), Decimal("200"))
        self.assertEqual((euro.quantity, euro.price, euro.value), (100, 1, 100))
        self.assertEqual((unit.code, unit.quantity, unit.price, unit.cost), (ISIN, Decimal("2.5"), 40, None))

    def test_refusals(self):
        for table, balance in ((None, 1), (supports(), 0), (supports(EURO), 500),
                               (supports(EURO, pages="2"), 100), (supports(EURO, EURO), 200)):
            with self.assertRaises(FormatChanged):
                lp.parse_supports(table, Decimal(balance))


class Securities(unittest.TestCase):
    def test_lines_and_empty_account(self):
        got = lp.parse_securities(securities([LINE, {"line": False, "titles": "", "cells": []}]), Decimal(100))
        self.assertEqual([(p.code, p.quantity, p.value) for p in got], [(ISIN, 4, 100)])
        empty = securities(message="PAS DE VALEURS DETENUES ACTUELLEMENT SUR CE COMPTE")
        self.assertEqual(lp.parse_securities(empty, Decimal(0)), [])

    def test_refusals(self):
        empty = securities(message="PAS DE VALEURS DETENUES ACTUELLEMENT SUR CE COMPTE")
        for table, balance in ((None, 0), (empty, 50), (securities(), 0), (securities([LINE]), 900),
                               (securities([LINE], pager="1/3"), 100),
                               (securities([{**LINE, "titles": ""}]), 100)):
            with self.assertRaises(FormatChanged):
                lp.parse_securities(table, Decimal(balance))


if __name__ == "__main__":
    unittest.main()
