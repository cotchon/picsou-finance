"""Routes and sign-in lifecycle with a fake browser: nothing reaches the bank."""

import asyncio
import os
import unittest
from unittest.mock import patch

from fastapi import HTTPException
from fastapi.testclient import TestClient
from picsou_sidecar import KEY_ENV, KEY_HEADER

import accounts_parser as ap
import bank
import main
import snapshot
from client import ContractNotOnline, LoginRefused


class Context:
    async def cookies(self):
        return [{"name": "a", "value": "b", "domain": ".particuliers.sg.fr"},
                {"name": "t", "value": "u", "domain": ".tracker.example"}]


class Session:
    def __init__(self, refusal=None, answers=(True,)):
        self.refusal, self.answers = refusal, list(answers)

    async def sign_in(self, identifier, code):
        if self.refusal:
            raise LoginRefused(self.refusal)
        return True

    async def validated(self):
        return self.answers.pop(0) if self.answers else False

    async def open_space(self):
        pass


def make(session, result=None, closed=None):
    closed = [] if closed is None else closed

    async def launch(cookies=None):
        return {"context": Context(), "session": session, "created_at": 9e9}

    async def dispose(state):
        closed.append(state)

    async def read(_):
        if isinstance(result, Exception):
            raise result
        return result or {"accounts": [], "unsupported": []}

    return bank.Bank(launch, dispose, read), closed


class Lifecycle(unittest.TestCase):
    def test_sign_in_approval_and_first_read(self):
        async def run():
            client, closed = make(Session(answers=[False, True]), {"accounts": [1], "unsupported": []})
            with patch.object(bank, "POLL_SECONDS", 0):
                started = await client.initiate("12345678", "123456")
                state = await client.complete(started["processId"])
            self.assertNotIn("tracker", state)
            self.assertEqual((await client.accounts(state))["accounts"], [1])
            self.assertEqual(len(closed), 1)
            with self.assertRaises(HTTPException) as again:
                await client.complete(started["processId"])
            self.assertEqual(again.exception.detail, "AUTH_ATTEMPT_EXPIRED")
        asyncio.run(run())

    def test_refusal_closes_the_browser_and_timeout_is_declared(self):
        async def run():
            client, closed = make(Session(refusal="echec_authent"))
            with self.assertRaises(HTTPException) as refused:
                await client.initiate("12345678", "123456")
            self.assertEqual((refused.exception.detail, len(closed)), ("INVALID_CREDENTIALS", 1))
            client, closed = make(Session(answers=[]))
            with patch.object(bank, "APPROVAL_SECONDS", 0):
                started = await client.initiate("12345678", "123456")
                with self.assertRaises(HTTPException) as late:
                    await client.complete(started["processId"])
            self.assertEqual((late.exception.detail, len(closed)), ("APP_VALIDATION_TIMEOUT", 1))
        asyncio.run(run())

    def test_a_failed_read_is_reported_by_the_sync(self):
        async def run():
            client, _ = make(Session(), ap.FormatChanged("x"))
            state = await client.complete((await client.initiate("12345678", "123456"))["processId"])
            with self.assertRaises(HTTPException) as read:
                await client.accounts(state)
            self.assertEqual(read.exception.detail, "PORTFOLIO_INCOMPLETE")
        asyncio.run(run())


class Routes(unittest.TestCase):
    def test_bad_input_is_never_echoed(self):
        with patch.dict(os.environ, {KEY_ENV: "k"}), TestClient(main.app) as client:
            for path, body, detail in (("/initiate", {"identifier": "1", "code": "999999"}, "INVALID_REQUEST"),
                                       ("/accounts", {"sessionState": "{}"}, "INVALID_SESSION_STATE")):
                answer = client.post(path, json=body, headers={KEY_HEADER: "k"})
                self.assertEqual((answer.status_code, answer.json()), (400, {"detail": detail}))


class Snapshot(unittest.TestCase):
    def test_kinds_representation_and_older_contract(self):
        def item(number, product, life=False, role="TITULAIRE", balance=100):
            return {"numeroCompteFormate": number, "id": number, "idTechnique": number, "labelToDisplay": product,
                    "produit": product, "assuranceVie": life, "groupeRoleDTO": role, "ferme": False,
                    "soldes": {"soldeActuel": balance, "devise": "EUR"}}

        class Fake:
            async def accounts(self):
                return {"commun": {"statut": "ok"}, "donnees": {"syntheseParGroupeProduit": [{"prestations": [
                    item("1", "LIVRETA", role="REPRESENTATION"), item("2", "AV", life=True),
                    item("3", "COMPTE_TITRE_GENERAL", balance=0), item("4", "OTHER")]}]}}

            async def life_contract(self, _):
                raise ContractNotOnline("x")

            async def older_supports(self, _):
                return {"pages": "1", "headers": ["Support", "Nombre", "Valeur", "Capital"], "rows": [
                    {"name": "FONDS", "details": "", "link": "", "cells": ["", "", "100,00 EUR"]}]}

            async def securities(self, _):
                return {"headers": [], "message": "PAS DE VALEURS DETENUES", "pager": "", "rows": []}

        got = asyncio.run(snapshot.read(Fake()))
        self.assertEqual([a["externalId"] for a in got["accounts"]], ["sg_1", "sg_2", "sg_3"])
        self.assertTrue(got["accounts"][0]["name"].endswith("(représentation)"))
        self.assertIsNone(got["accounts"][1]["positions"][0]["isin"])
        self.assertEqual(got["accounts"][2]["positions"], [])
        self.assertEqual(got["unsupported"], [{"externalId": "sg_4", "familyCode": "OTHER"}])


if __name__ == "__main__":
    unittest.main()
