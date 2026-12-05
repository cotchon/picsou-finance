//! The Société Générale connector over HTTP, the sidecar stubbed: strict login, approval,
//! accounts and life contracts, deleted and unlisted accounts, and refusal of partial reads.
//! Every value here is synthetic.

use picsou::connectors::sidecar::SidecarSyncStatus;
use picsou::ledger::sidecar::SidecarBank;
use serde_json::{Value, json};
use wiremock::MockServer;

use super::support::{admin, answer, app_with_sidecar, count, fail, member, n, session_of, settle};

const URL: &str = "SG_AUTH_URL";
const BANK: SidecarBank = SidecarBank::SocieteGenerale;

fn acct(id: &str, kind: &str, balance: &str, gain: Option<&str>, positions: Value) -> Value {
    json!({
        "externalId": id, "kind": kind, "name": id, "balance": n(balance), "currency": "EUR",
        "gain": gain.map(n), "positions": positions, "snapshotComplete": true
    })
}

fn support(code: &str, quantity: &str, value: &str, pnl: Option<&str>) -> Value {
    json!({ "code": code, "isin": null, "label": code, "quantity": n(quantity),
            "value": n(value), "pnl": pnl.map(n) })
}

fn snapshot(accounts: Vec<Value>) -> Value {
    json!({ "accounts": accounts, "unsupported": [], "sessionState": "rotated" })
}

async fn sign_in(client: &picsou::testing::Client) -> u16 {
    let started = client
        .post("/api/sg/auth/initiate")
        .json(&json!({ "identifier": "12345678", "code": "123456" }))
        .send()
        .await;
    assert_eq!(started.status, 200, "{}", started.text());
    client
        .post("/api/sg/auth/complete")
        .json(&json!({ "processId": started.json()["processId"] }))
        .send()
        .await
        .status
        .into()
}

async fn stub_login(sidecar: &MockServer) {
    answer(
        sidecar,
        "/initiate",
        json!({ "processId": "p-1", "mfaRequired": true }),
    )
    .await;
}

#[tokio::test]
async fn malformed_bodies_never_reach_the_sidecar() {
    let sidecar = MockServer::start().await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, _) = admin(&app).await;
    for body in [
        json!({ "identifier": "1234567", "code": "123456" }),
        json!({ "identifier": "12345678", "code": "12345" }),
        json!({ "identifier": "12345678" }),
        json!({ "identifier": "12345678", "code": "123456", "x": 1 }),
        json!([]),
    ] {
        let status = client
            .post("/api/sg/auth/initiate")
            .json(&body)
            .send()
            .await
            .status;
        assert_eq!(status, 400, "{body}");
    }
    assert!(sidecar.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_attempt_belongs_to_its_member_and_nothing_typed_is_stored() {
    let sidecar = MockServer::start().await;
    stub_login(&sidecar).await;
    fail(
        &sidecar,
        "/complete",
        408,
        json!({ "detail": "APP_VALIDATION_TIMEOUT" }),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    let (other, _) = member(&app, "dominique").await;
    client
        .post("/api/sg/auth/initiate")
        .json(&json!({ "identifier": "12345678", "code": "123456" }))
        .send()
        .await;
    let stolen = other
        .post("/api/sg/auth/complete")
        .json(&json!({ "processId": "p-1" }))
        .send()
        .await;
    assert_eq!(stolen.json()["code"], "AUTH_ATTEMPT_EXPIRED");
    let late = client
        .post("/api/sg/auth/complete")
        .json(&json!({ "processId": "p-1" }))
        .send()
        .await;
    assert_eq!(late.json()["code"], "APP_VALIDATION_TIMEOUT");
    assert!(session_of(&app, BANK, member_id).await.is_none());
}

#[tokio::test]
async fn accounts_and_life_contracts_are_imported_and_a_deleted_one_stays_deleted() {
    let sidecar = MockServer::start().await;
    stub_login(&sidecar).await;
    answer(&sidecar, "/complete", json!({ "sessionState": "jar" })).await;
    answer(
        &sidecar,
        "/accounts",
        snapshot(vec![
            acct("sg_001", "CHECKING", "-12.50", None, Value::Null),
            acct("sg_002", "LIVRET_A", "100", None, Value::Null),
            acct("sg_003", "COMPTE_TITRES", "0", None, json!([])),
            acct(
                "sg_004",
                "ASSURANCE_VIE",
                "500",
                Some("40"),
                json!([support("AAA", "5", "500", None)]),
            ),
            acct(
                "sg_005",
                "ASSURANCE_VIE",
                "200",
                None,
                json!([support("EUROS", "200", "200", None)]),
            ),
        ]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    assert_eq!(sign_in(&client).await, 200);
    settle(&app).await;
    let session = session_of(&app, BANK, member_id).await.unwrap();
    assert_eq!(session.sync_status, SidecarSyncStatus::Success);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM account WHERE provider = 'Société Générale'"
        )
        .await,
        5
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM account WHERE external_account_id LIKE 'sg_life_%'"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM account_holding WHERE isin IS NULL"
        )
        .await,
        2
    );

    let accounts: Value = client.get("/api/accounts").send().await.json();
    let life = accounts
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "sg_004")
        .unwrap();
    let id = life["id"].as_i64().unwrap();
    let deleted = client.delete(&format!("/api/accounts/{id}")).send().await;
    assert!(deleted.status.is_success(), "{}", deleted.text());
    assert_eq!(client.post("/api/sg/sync").send().await.status, 202);
    settle(&app).await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM account WHERE provider = 'Société Générale' AND deleted_at IS NULL").await,
        4
    );
}

#[tokio::test]
async fn a_partial_portfolio_is_refused_and_writes_nothing() {
    let sidecar = MockServer::start().await;
    stub_login(&sidecar).await;
    answer(&sidecar, "/complete", json!({ "sessionState": "jar" })).await;
    answer(
        &sidecar,
        "/accounts",
        snapshot(vec![
            acct("sg_001", "CHECKING", "10", None, Value::Null),
            acct(
                "sg_004",
                "ASSURANCE_VIE",
                "500",
                None,
                json!([support("AAA", "1", "100", None)]),
            ),
        ]),
    )
    .await;
    let app = app_with_sidecar(URL, &sidecar).await;
    let (client, member_id) = admin(&app).await;
    assert_eq!(sign_in(&client).await, 200);
    settle(&app).await;
    let session = session_of(&app, BANK, member_id).await.unwrap();
    assert_eq!(session.sync_status, SidecarSyncStatus::Failed);
    assert_eq!(count(&app, "SELECT count(*) FROM account").await, 0);

    let removed = client.delete("/api/sg/session").send().await;
    assert_eq!(removed.status, 200);
    assert!(session_of(&app, BANK, member_id).await.is_none());
}
