# Feature: Société Générale (SG) sync

> Last updated: 2026-12-05

## Context

Enable Banking reaches SG payment accounts only. This connector also reads regulated savings,
securities accounts and life insurance.

## How it works

1. The member types the client number (8 digits) and the secret code (6 digits). The backend
   forwards them once to `sg-auth` and keeps neither.
2. `sg-auth` opens the bank's own login page in Chromium, reads the shuffled keypad and clicks the
   digits: the page's script builds the sign-in request. The code is submitted exactly once.
3. The sidecar asks for the validation in the SG app and `/api/sg/auth/complete` waits for it
   (120 s). It then reads every account in the same browser.
4. Only the `sg.fr` cookies are kept, encrypted, in `sidecar_session` (`SOCIETE_GENERALE`).

### Data sources

| Data | Source |
|---|---|
| Accounts and balances | `/icd/cbo/data/liste-prestation-v2-authsec.json` |
| Life insurance | `/icd/avd/data/api/v1/*` JSON; contracts it refuses are read from `/asv/AVI/asvcns20a.html` |
| Securities lines | table of `/brs/cct/comti20.html` |

### Mapping

- Products: `COMPTE_COURANT`, `LIVRETA`, `LDD`, `LEP`, `COMPTE_TITRE_GENERAL` and any contract flagged
  as life insurance. Other products are listed as unsupported and left alone.
- Accounts held as a legal representative are imported with "(représentation)" in their name. A
  deleted account is not recreated.
- External ids: `sg_<number>`, life contracts `sg_life_<number>`.
- Life supports store no ISIN, so a market quote never replaces the insurer's value. The
  contract's gain is used when the bank states it; the older pages show none.
- A euro fund shown without units is held as its value in units of 1 EUR.

### Safety

A keypad that does not read as exactly the ten digits stops before anything is sent. A refused
sign-in is never retried (the bank blocks access after a few errors). An account that cannot be
read in full fails the whole sync, and the supports or lines must add up to the account.

## Verification boundary

- **Verified on one real account, through Picsou:** sign-in with app validation, account list and
  balances (current accounts, Livret A, LDDS, accounts held as a legal representative), life
  insurance read both through JSON and from the older pages, the empty securities account, and a
  second sync right after the first one with no new sign-in.
- **Unknown:** how long the stored session stays valid, so whether a later sync needs the member.
- **Never verified live:** securities lines (the test account holds none), LEP, PEA, PER, loans,
  cards and transaction history (not imported), sign-in without a second factor or with SMS.

## Tests

`services/sg-auth/test_*.py` and `backend-rs/tests/integration/connectors/sg.rs`, on synthetic data.

## References

The open-source woob `societegenerale` module (LGPL) was read as documentation; no code was copied.
