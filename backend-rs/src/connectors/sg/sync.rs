//! SG sign-in and import. Fail closed: an incomplete snapshot never replaces what a previous sync
//! imported, and products the connector does not read are left alone.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use crate::db::AsDbHandle;
use crate::db::DbHandle;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::connectors::sidecar::pending::{Pending, PendingLogins};
use crate::connectors::sidecar::session::{self, SidecarSession, SidecarSyncStatus};
use crate::connectors::sidecar::template::SessionView;
use crate::connectors::sidecar::{
    JobResult, SidecarClient, SidecarSessionState, SyncError, SyncJob, SyncStrategy, SyncTemplate,
};
use crate::error::{AppError, AppResult};
use crate::ledger::accounts::{self, NewAccount};
use crate::ledger::decimal::{HALF_UP, divide};
use crate::ledger::model::{
    Account, AccountType, HoldingDraft, SG_EXTERNAL_ID_PREFIX, SG_LIFE_EXTERNAL_ID_PREFIX,
};
use crate::ledger::prices::PriceNeeds;
use crate::ledger::providers::SOCIETE_GENERALE as PROVIDER;
use crate::ledger::sidecar::{SidecarBank, SidecarErrorCode, SourceSyncResult};
use crate::ledger::sync_values::{clean, limit, sum_complete, weighted_average};
use crate::ledger::valuation::SnapshotContext;
use crate::ledger::{holdings, members, snapshots};

const BANK: SidecarBank = SidecarBank::SocieteGenerale;
const SOURCE: &str = "sg";
const EXTERNAL_ID_PREFIX: &str = SG_EXTERNAL_ID_PREFIX;
const MAX_EXTERNAL_ID_LENGTH: usize = 100;
const MAX_TICKER_LENGTH: usize = 30;
const MAX_UNSUPPORTED: usize = 100;
const ATTEMPT_SECONDS: i64 = 600;
const INITIATE_TIMEOUT: Duration = Duration::from_secs(120);
/// Above the sidecar's 120 s wait for the approval plus its first read of every account.
const COMPLETE_TIMEOUT: Duration = Duration::from_secs(240);
const ACCOUNTS_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitiateResponse {
    pub process_id: String,
    pub mfa_required: bool,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatusResponse {
    pub is_active: bool,
    pub sync_status: SidecarSyncStatus,
    pub last_sync_started_at: Option<DateTime<Utc>>,
    pub last_sync_completed_at: Option<DateTime<Utc>>,
    pub last_sync_error: Option<SidecarErrorCode>,
}

impl SessionView for SessionStatusResponse {
    fn is_active(&self) -> bool {
        self.is_active
    }

    fn last_sync_error(&self) -> Option<SidecarErrorCode> {
        self.last_sync_error
    }
}

fn to_status(session: &SidecarSession) -> SessionStatusResponse {
    SessionStatusResponse {
        is_active: session.active,
        sync_status: session.sync_status,
        last_sync_started_at: session.last_sync_started_at,
        last_sync_completed_at: session.last_sync_completed_at,
        last_sync_error: session.last_sync_error,
    }
}

// --- adapter -----------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct InitiateResult {
    process_id: Option<String>,
    mfa_required: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ReauthResult {
    mfa_required: bool,
    session_state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Position {
    code: Option<String>,
    isin: Option<String>,
    label: Option<String>,
    quantity: Option<Decimal>,
    value: Option<Decimal>,
    pnl: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountData {
    external_id: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    balance: Option<Decimal>,
    currency: Option<String>,
    /// The contract's own gain, when the bank states one.
    gain: Option<Decimal>,
    positions: Option<Vec<Position>>,
    snapshot_complete: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Unsupported {
    external_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountsSnapshot {
    accounts: Option<Vec<AccountData>>,
    unsupported: Option<Vec<Unsupported>>,
    session_state: Option<String>,
}

fn error(code: SidecarErrorCode, message: &str) -> SyncError {
    SyncError::new(code, message)
}

/// The code with the bank's own wording.
fn declared(code: SidecarErrorCode, fallback: &str) -> SyncError {
    error(code, BANK.message(code).unwrap_or(fallback))
}

/// One login step, never retried: a replayed code would burn another attempt at the bank.
async fn auth_post<T: DeserializeOwned>(
    state: &AppState,
    path: &str,
    body: &Value,
    timeout: Duration,
    message: &str,
) -> Result<T, SyncError> {
    let client = SidecarClient::new(state, BANK, SidecarErrorCode::AuthAttemptExpired);
    let response = client
        .post_raw(path, body, timeout)
        .await
        .map_err(|e| client.map_call_error(message, e))?;
    if !response.is_success() {
        return Err(match response.status.as_u16() {
            408 => declared(SidecarErrorCode::AppValidationTimeout, message),
            429 => declared(SidecarErrorCode::RateLimited, message),
            _ => client.map_status(
                message,
                &response,
                Some(SidecarErrorCode::InvalidCredentials),
            ),
        });
    }
    client
        .decode(message, &response)?
        .ok_or_else(|| client.coded(SidecarErrorCode::UpstreamUnavailable, message))
}

// --- login ---------------------------------------------------------------------------

fn template() -> SyncTemplate<Strategy> {
    SyncTemplate::new(BANK, Strategy, false)
}

fn logins(state: &AppState) -> &PendingLogins {
    &state.connectors.sg_logins
}

fn expired() -> AppError {
    error(
        SidecarErrorCode::AuthAttemptExpired,
        "This Société Générale sign-in attempt expired. Please start again.",
    )
    .into()
}

pub async fn initiate_auth(
    state: &AppState,
    identifier: &str,
    code: &str,
    member_id: i64,
) -> AppResult<InitiateResponse> {
    let logins = logins(state);
    let generation = logins.generation(member_id);
    let result: InitiateResult = auth_post(
        state,
        "/initiate",
        &json!({ "identifier": identifier, "code": code }),
        INITIATE_TIMEOUT,
        "Could not start the Société Générale login",
    )
    .await?;
    let Some(process_id) = result.process_id.filter(|p| clean(Some(p)).is_some()) else {
        return Err(error(
            SidecarErrorCode::UpstreamFormatChanged,
            "Société Générale did not return a sign-in attempt",
        )
        .into());
    };
    let _write = logins.write_lock().await;
    if generation != logins.generation(member_id) {
        return Err(expired());
    }
    let now = state.clock.now();
    logins.evict_expired(now);
    // Only the ownership of the attempt is remembered: neither the number nor the code.
    logins.put(
        process_id.clone(),
        Pending {
            login: identifier.to_owned(),
            password: code.to_owned(),
            site: None,
            expires_at: now + chrono::Duration::seconds(ATTEMPT_SECONDS),
            member_id,
            generation,
        },
    );
    Ok(InitiateResponse {
        process_id,
        mfa_required: result.mfa_required,
    })
}

pub async fn complete_auth(
    state: &AppState,
    process_id: &str,
    member_id: i64,
) -> AppResult<SessionStatusResponse> {
    let logins = logins(state);
    let attempt = logins
        .get(process_id)
        .filter(|p| p.member_id == member_id && p.expires_at > state.clock.now())
        .ok_or_else(expired)?;
    // The sidecar consumes the attempt whatever the outcome.
    logins.remove(process_id);
    let response: SidecarSessionState = auth_post(
        state,
        "/complete",
        &json!({ "processId": process_id }),
        COMPLETE_TIMEOUT,
        "Could not finish the Société Générale login",
    )
    .await?;
    let Some(plain_state) = response.session_state.filter(|s| clean(Some(s)).is_some()) else {
        return Err(invalid("Société Générale did not return a session").into());
    };
    let encrypted_credentials = (!attempt.login.is_empty() && !attempt.password.is_empty())
        .then(|| {
            state.crypto.encrypt(
                &json!({ "identifier": attempt.login, "code": attempt.password }).to_string(),
            )
        })
        .transpose()?;
    let template = template();
    let job = {
        let _write = logins.write_lock().await;
        if attempt.generation != logins.generation(member_id) {
            return Err(expired());
        }
        let mut tx = state.db.begin().await?;
        let job = template
            .insert_queued(
                state,
                &mut tx.as_handle(),
                member_id,
                plain_state,
                false,
                |session| {
                    session.encrypted_credentials = encrypted_credentials;
                    Ok(())
                },
            )
            .await?;
        tx.commit().await?;
        job
    };
    let status = get_status(state, member_id).await?;
    template.submit(state, job)?;
    Ok(status)
}

// --- sync ------------------------------------------------------------------------------

pub async fn queue_sync(state: &AppState, member_id: i64) -> AppResult<SessionStatusResponse> {
    let session = template().queue(state, member_id, false).await?;
    Ok(to_status(&session))
}

pub struct Strategy;

pub struct Prepared {
    accounts: Vec<PreparedAccount>,
    unsupported: Vec<String>,
}

struct PreparedAccount {
    external_id: String,
    name: String,
    account_type: AccountType,
    balance_eur: Decimal,
    invested_eur: Decimal,
    /// Set for a life contract whose gain the bank states: its cost basis without lines' costs.
    contract_cost_eur: Option<Decimal>,
    /// False when an investment account's detail page (supports/securities) was unavailable:
    /// update the account balance and keep its existing holdings and cost basis untouched.
    positions_complete: bool,
    positions: Vec<PreparedPosition>,
}

#[derive(Debug, Clone)]
struct PreparedPosition {
    ticker: String,
    isin: Option<String>,
    name: String,
    quantity: Decimal,
    average_buy_in_eur: Option<Decimal>,
    value_eur: Decimal,
    pnl_eur: Option<Decimal>,
}

#[async_trait]
impl SyncStrategy for Strategy {
    type Prepared = Prepared;

    async fn fetch(&self, state: &AppState, job: &SyncJob) -> JobResult<Prepared> {
        let snapshot = match fetch_accounts(state, &job.plain_state).await {
            Ok(snapshot) => snapshot,
            Err(err) if err.code() == Some(SidecarErrorCode::SessionExpired.as_str()) => {
                reauthenticate_and_fetch(state, job).await?
            }
            Err(err) => return Err(err.into()),
        };
        let session_state = snapshot.session_state.clone();
        let prepared = prepare(state, snapshot).await?;
        store_refreshed_state(state, job, session_state).await?;
        Ok(prepared)
    }

    async fn commit(
        &self,
        state: &AppState,
        conn: &mut DbHandle<'_>,
        _session: &mut SidecarSession,
        job: &SyncJob,
        prepared: &Prepared,
        synced_at: DateTime<Utc>,
    ) -> JobResult<()> {
        if members::find_by_id(&mut *conn, job.member_id)
            .await?
            .is_none()
        {
            return Err(AppError::NotFound("Family member not found".to_owned()).into());
        }
        // Read before the upserts: only what a previous sync imported can be closed.
        let imported =
            accounts::find_all_by_member_and_provider(&mut *conn, job.member_id, PROVIDER).await?;
        for data in &prepared.accounts {
            upsert_account(state, conn, data, job.member_id, synced_at).await?;
        }
        close_unlisted_accounts(state, conn, prepared, imported, job.member_id, synced_at).await
    }

    fn price_needs(&self, prepared: &Prepared) -> PriceNeeds {
        let mut needs = PriceNeeds::default();
        for account in &prepared.accounts {
            needs.account(
                account.account_type,
                "EUR",
                None,
                account
                    .positions
                    .iter()
                    .filter(|p| p.isin.is_some())
                    .map(|p| p.ticker.as_str()),
            );
            for p in &account.positions {
                needs.isin(p.isin.as_deref());
            }
        }
        needs
    }

    fn describe(&self, prepared: &Prepared) -> String {
        format!(
            "accounts={}, unsupported={}",
            prepared.accounts.len(),
            prepared.unsupported.len()
        )
    }

    fn redacts_unexpected_failures(&self) -> bool {
        true
    }

    async fn on_failure(
        &self,
        _conn: &mut DbHandle<'_>,
        session: &mut SidecarSession,
        code: SidecarErrorCode,
    ) -> JobResult<()> {
        if code == SidecarErrorCode::InvalidCredentials {
            session.encrypted_credentials = None;
        }
        Ok(())
    }
}

async fn fetch_accounts(state: &AppState, session_state: &str) -> Result<AccountsSnapshot, SyncError> {
    SidecarClient::new(state, BANK, SidecarErrorCode::SessionExpired)
        .post(
            "/accounts",
            &json!({ "sessionState": session_state }),
            ACCOUNTS_TIMEOUT,
            "Could not fetch Société Générale accounts",
            Some(SidecarErrorCode::SessionExpired),
        )
        .await
}

async fn reauthenticate_and_fetch(
    state: &AppState,
    job: &SyncJob,
) -> JobResult<AccountsSnapshot> {
    let current = {
        let mut tx = state.db.begin().await?;
        let found = session::find_by_id_for_update(&mut tx, job.session_id, job.member_id).await?;
        tx.commit().await?;
        found
    };
    let Some(encrypted) = current
        .filter(|s| s.active && s.sync_status == SidecarSyncStatus::Running)
        .and_then(|s| s.encrypted_credentials)
    else {
        return Err(error(
            SidecarErrorCode::SessionExpired,
            "Société Générale session expired",
        )
        .into());
    };
    let creds: Value = state
        .crypto
        .decrypt(&encrypted)
        .ok()
        .and_then(|plain| serde_json::from_str(&plain).ok())
        .ok_or_else(|| {
            error(
                SidecarErrorCode::SessionExpired,
                "Société Générale session expired",
            )
        })?;
    let (Some(identifier), Some(code)) = (
        creds.get("identifier").and_then(Value::as_str),
        creds.get("code").and_then(Value::as_str),
    ) else {
        return Err(error(
            SidecarErrorCode::SessionExpired,
            "Société Générale session expired",
        )
        .into());
    };
    let result: ReauthResult = match SidecarClient::new(state, BANK, SidecarErrorCode::SessionExpired)
        .post(
            "/reauth",
            &json!({
                "identifier": identifier,
                "code": code,
                "sessionState": job.plain_state,
            }),
            INITIATE_TIMEOUT,
            "Could not renew the Société Générale session",
            Some(SidecarErrorCode::InvalidCredentials),
        )
        .await
    {
        Ok(result) => result,
        Err(e) => {
            if e.code() == Some(SidecarErrorCode::InvalidCredentials.as_str()) {
                clear_stored_credentials(state, job).await?;
            }
            return Err(e.into());
        }
    };
    if result.mfa_required {
        return Err(error(
            SidecarErrorCode::SessionExpired,
            "Société Générale requires interactive validation",
        )
        .into());
    }
    let Some(new_state) = result.session_state.filter(|s| clean(Some(s)).is_some()) else {
        return Err(invalid("Société Générale returned no session").into());
    };
    store_refreshed_state(state, job, Some(new_state.clone())).await?;
    Ok(fetch_accounts(state, &new_state).await?)
}

async fn clear_stored_credentials(state: &AppState, job: &SyncJob) -> JobResult<()> {
    let mut tx = state.db.begin().await?;
    if let Some(mut current) =
        session::find_by_id_for_update(&mut tx, job.session_id, job.member_id).await?
        && current.active
        && current.sync_status == SidecarSyncStatus::Running
    {
        current.encrypted_credentials = None;
        session::save(&mut tx, &current, state.clock.now()).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The sidecar rotates the cookie jar on every read: the new one replaces the stored one while
/// the job still owns the session.
async fn store_refreshed_state(
    state: &AppState,
    job: &SyncJob,
    plain_state: Option<String>,
) -> JobResult<()> {
    let Some(plain_state) = plain_state.filter(|s| clean(Some(s)).is_some()) else {
        return Ok(());
    };
    let mut tx = state.db.begin().await?;
    if let Some(mut current) =
        session::find_by_id_for_update(&mut tx, job.session_id, job.member_id).await?
        && current.active
        && current.sync_status == SidecarSyncStatus::Running
    {
        let now = state.clock.now();
        current.update_session_state(state.crypto.encrypt(&plain_state)?, now);
        session::save(&mut tx, &current, now).await?;
    }
    tx.commit().await?;
    Ok(())
}

fn invalid(message: &str) -> SyncError {
    error(SidecarErrorCode::InvalidData, message)
}

async fn prepare(state: &AppState, snapshot: AccountsSnapshot) -> Result<Prepared, SyncError> {
    let raw = snapshot.accounts.unwrap_or_default();
    if raw.is_empty() {
        return Err(error(
            SidecarErrorCode::PortfolioIncomplete,
            "Société Générale returned no account",
        ));
    }
    let mut seen = HashSet::new();
    let mut accounts = Vec::with_capacity(raw.len());
    for account in raw {
        if account.snapshot_complete.is_none() {
            return Err(error(
                SidecarErrorCode::PortfolioIncomplete,
                "Société Générale returned an incomplete snapshot",
            ));
        }
        let prepared = prepare_account(state, account).await?;
        if !seen.insert(prepared.external_id.clone()) {
            return Err(invalid("Société Générale returned duplicate accounts"));
        }
        accounts.push(prepared);
    }
    let unsupported = snapshot
        .unsupported
        .unwrap_or_default()
        .into_iter()
        .take(MAX_UNSUPPORTED)
        .filter_map(|u| clean(u.external_id.as_deref()))
        .collect();
    Ok(Prepared {
        accounts,
        unsupported,
    })
}

async fn prepare_account(
    state: &AppState,
    account: AccountData,
) -> Result<PreparedAccount, SyncError> {
    let account_type = match account.kind.as_deref() {
        Some("CHECKING") => AccountType::Checking,
        Some("LIVRET_A") => AccountType::LivretA,
        Some("LDDS") => AccountType::Ldds,
        Some("LEP") => AccountType::Lep,
        Some("COMPTE_TITRES") => AccountType::CompteTitres,
        Some("ASSURANCE_VIE") => AccountType::AssuranceVie,
        // Never guess: an unknown kind means the format moved under us.
        _ => {
            return Err(error(
                SidecarErrorCode::UpstreamFormatChanged,
                "Société Générale returned an unknown account kind",
            ));
        }
    };
    let number = clean(account.external_id.as_deref())
        .and_then(|id| id.strip_prefix(EXTERNAL_ID_PREFIX).map(str::to_owned))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| invalid("Société Générale returned an invalid account identifier"))?;
    let life = account_type == AccountType::AssuranceVie;
    let external_id = if life {
        format!("{SG_LIFE_EXTERNAL_ID_PREFIX}{number}")
    } else {
        format!("{EXTERNAL_ID_PREFIX}{number}")
    };
    if external_id.len() > MAX_EXTERNAL_ID_LENGTH {
        return Err(invalid(
            "Société Générale returned an invalid account identifier",
        ));
    }
    let Some(balance) = account.balance else {
        return Err(invalid(
            "Société Générale returned an account without a balance",
        ));
    };
    if !clean(account.currency.as_deref()).is_some_and(|c| c.eq_ignore_ascii_case("EUR")) {
        return Err(invalid("Société Générale returned a non-euro account"));
    }
    if account_type != AccountType::Checking && balance < Decimal::ZERO {
        return Err(invalid(
            "Société Générale returned a negative balance on a savings product",
        ));
    }
    let invests = life || account_type == AccountType::CompteTitres;
    let positions_complete = account.snapshot_complete == Some(true);
    if !invests && !positions_complete {
        return Err(error(
            SidecarErrorCode::PortfolioIncomplete,
            "Société Générale returned an incomplete snapshot",
        ));
    }
    let raw = match (invests, positions_complete, account.positions) {
        (true, true, Some(positions)) => positions,
        (true, false, None) | (false, true, None) => Vec::new(),
        _ => {
            return Err(invalid(
                "Société Générale reported positions that do not match the account type",
            ));
        }
    };
    let positions = prepare_positions(state, raw, life).await?;
    if invests && positions_complete {
        let lines: Decimal = positions.iter().map(|p| p.value_eur).sum();
        let slack = (balance / Decimal::ONE_HUNDRED).max(Decimal::ONE);
        if (lines - balance).abs() > slack {
            return Err(error(
                SidecarErrorCode::PortfolioIncomplete,
                "Société Générale returned an incomplete portfolio",
            ));
        }
    }
    let contract_cost_eur = account.gain.filter(|_| life).map(|gain| balance - gain);
    // Without a stated gain or a cost on every line, no gain is claimed.
    let from_lines = || {
        positions
            .iter()
            .map(|p| p.pnl_eur)
            .try_fold(Decimal::ZERO, |sum, pnl| pnl.map(|p| sum + p))
    };
    let invested_eur = contract_cost_eur
        .or_else(|| {
            (!positions.is_empty())
                .then(from_lines)
                .flatten()
                .map(|gain| balance - gain)
        })
        .unwrap_or(balance);
    Ok(PreparedAccount {
        external_id,
        name: limit(account.name.as_deref(), 100, "Société Générale account"),
        account_type,
        balance_eur: balance,
        invested_eur,
        contract_cost_eur,
        positions_complete,
        positions,
    })
}

/// A life contract's supports are the insurer's own: no ISIN is stored for them, so that a market
/// quote never replaces the insurer's value. A securities line is a listed instrument.
async fn prepare_positions(
    state: &AppState,
    raw: Vec<Position>,
    life: bool,
) -> Result<Vec<PreparedPosition>, SyncError> {
    let mut positions: Vec<PreparedPosition> = Vec::new();
    let mut isin_by_ticker = BTreeMap::new();
    for position in raw {
        let (Some(quantity), Some(value)) = (position.quantity, position.value) else {
            return Err(invalid("Société Générale returned an incomplete position"));
        };
        if quantity.is_zero() {
            continue;
        }
        let (ticker, isin) = if life {
            let code = clean(position.code.as_deref())
                .ok_or_else(|| invalid("Société Générale returned an unnamed support"))?;
            let ticker: String = format!("SG-LIFE-{code}")
                .chars()
                .take(MAX_TICKER_LENGTH)
                .collect();
            (ticker, None)
        } else {
            let isin = clean(position.isin.as_deref())
                .map(|i| i.to_uppercase())
                .ok_or_else(|| invalid("Société Générale returned a line without an ISIN"))?;
            let resolved = state.connectors.seams.isin.resolve(&isin).await;
            let ticker = clean(Some(&resolved.ticker))
                .filter(|t| t.encode_utf16().count() <= MAX_TICKER_LENGTH)
                .unwrap_or_else(|| isin.clone());
            isin_by_ticker.insert(ticker.clone(), isin.clone());
            (ticker, Some(isin))
        };
        if positions
            .iter()
            .any(|p| p.ticker == ticker && p.isin != isin)
        {
            return Err(invalid(
                "Société Générale returned two instruments under one ticker",
            ));
        }
        let line = PreparedPosition {
            name: limit(position.label.as_deref(), 100, &ticker),
            ticker: ticker.clone(),
            isin,
            quantity,
            average_buy_in_eur: position
                .pnl
                .map(|pnl| divide(value - pnl, quantity, 8, HALF_UP)),
            value_eur: value,
            pnl_eur: position.pnl,
        };
        match positions.iter_mut().find(|p| p.ticker == ticker) {
            Some(existing) => *existing = merge(existing, &line),
            None => positions.push(line),
        }
    }
    if !isin_by_ticker.is_empty() {
        state
            .connectors
            .seams
            .security_identities
            .record(&isin_by_ticker, state.clock.now())
            .await;
    }
    positions.retain(|p| !p.quantity.is_zero());
    Ok(positions)
}

fn merge(left: &PreparedPosition, right: &PreparedPosition) -> PreparedPosition {
    let quantity = left.quantity + right.quantity;
    PreparedPosition {
        ticker: left.ticker.clone(),
        isin: left.isin.clone(),
        name: left.name.clone(),
        quantity,
        average_buy_in_eur: weighted_average(
            left.average_buy_in_eur,
            left.quantity,
            right.average_buy_in_eur,
            right.quantity,
            quantity,
        ),
        value_eur: left.value_eur + right.value_eur,
        pnl_eur: sum_complete(left.pnl_eur, right.pnl_eur),
    }
}

fn snapshot_context(state: &AppState) -> SnapshotContext<'_> {
    SnapshotContext {
        prices: &*state.ledger.prices,
        today: state.clock.today(),
        now: state.clock.now(),
    }
}

async fn upsert_account(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    data: &PreparedAccount,
    member_id: i64,
    synced_at: DateTime<Utc>,
) -> JobResult<()> {
    let existing =
        accounts::find_by_external_id_and_member(&mut *conn, &data.external_id, member_id).await?;
    let mut account = match existing {
        Some(account) => account,
        None => {
            // An account the member deleted, such as one held for someone else, stays deleted.
            if accounts::exists_soft_deleted_by_external_id(
                &mut *conn,
                &data.external_id,
                member_id,
            )
            .await?
            {
                return Ok(());
            }
            let mut draft = NewAccount::new(member_id, data.name.clone(), data.account_type);
            draft.external_account_id = Some(data.external_id.clone());
            draft.provider = Some(PROVIDER.to_owned());
            draft.is_manual = false;
            draft.color = color_for(data.account_type).to_owned();
            accounts::insert(&mut *conn, &draft, state.clock.now()).await?
        }
    };
    account.name = data.name.clone();
    account.account_type = data.account_type;
    account.provider = Some(PROVIDER.to_owned());
    account.currency = "EUR".to_owned();
    account.is_manual = false;
    account.current_balance = data.balance_eur;
    account.cash_balance = None;
    if data.positions_complete {
        account.provider_invested_eur = data.contract_cost_eur;
    }
    account.last_synced_at = Some(synced_at);
    let saved = accounts::update(&mut *conn, &account, state.clock.now()).await?;
    if data.positions_complete {
        let drafts: Vec<HoldingDraft> = data
            .positions
            .iter()
            .map(|p| HoldingDraft {
                ticker: p.ticker.clone(),
                isin: p.isin.clone(),
                name: Some(p.name.clone()),
                quantity: p.quantity,
                average_buy_in: p.average_buy_in_eur,
                current_price: Some(divide(p.value_eur, p.quantity, 8, HALF_UP)),
                provider_value_eur: Some(p.value_eur),
                provider_pnl_eur: p.pnl_eur,
                last_synced_at: Some(synced_at),
                ..HoldingDraft::default()
            })
            .collect();
        holdings::replace_all(&mut *conn, saved.id, &drafts, state.clock.now()).await?;
    }
    let invested_eur = if data.positions_complete {
        data.invested_eur
    } else {
        saved.provider_invested_eur.unwrap_or(data.balance_eur)
    };
    let ctx: SnapshotContext<'_> = snapshot_context(state);
    snapshots::upsert(
        &mut *conn,
        saved.id,
        data.balance_eur,
        invested_eur,
        ctx.today,
        ctx.now,
    )
    .await?;
    Ok(())
}

/// Zeroes the imported accounts a complete snapshot no longer lists: the customer closed or
/// transferred them (closed at zero, not soft deleted, which would block an account that
/// reopens). Only this snapshot's provider is in scope, so the two brands never close each
/// other, and only ids this connector wrote. A product listed as unsupported is still held and
/// keeps its balance; a capped list may hide one, so nothing is closed then.
async fn close_unlisted_accounts(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    prepared: &Prepared,
    imported: Vec<Account>,
    member_id: i64,
    synced_at: DateTime<Utc>,
) -> JobResult<()> {
    if prepared.unsupported.len() >= MAX_UNSUPPORTED {
        tracing::warn!(
            "Société Générale unsupported-product list is capped, keeping every unlisted account (member={member_id})"
        );
        return Ok(());
    }
    let mut kept: HashSet<String> = prepared
        .accounts
        .iter()
        .map(|a| a.external_id.clone())
        .collect();
    // A product listed as unsupported is still held: it keeps its balance.
    kept.extend(prepared.unsupported.iter().cloned());
    for mut account in imported {
        let in_scope = account
            .external_account_id
            .as_deref()
            .is_some_and(|id| id.starts_with(EXTERNAL_ID_PREFIX) && !kept.contains(id));
        if !in_scope || account.current_balance.is_zero() {
            continue;
        }
        tracing::info!(
            "Société Générale no longer lists an imported account, closing it at zero (member={member_id}; account={})",
            account.id
        );
        account.current_balance = Decimal::ZERO;
        account.cash_balance = None;
        account.last_synced_at = Some(synced_at);
        let saved = accounts::update(&mut *conn, &account, state.clock.now()).await?;
        holdings::delete_by_account(&mut *conn, saved.id).await?;
        snapshots::upsert(
            &mut *conn,
            saved.id,
            Decimal::ZERO,
            Decimal::ZERO,
            state.clock.today(),
            state.clock.now(),
        )
        .await?;
    }
    Ok(())
}

fn color_for(account_type: AccountType) -> &'static str {
    match account_type {
        AccountType::CompteTitres => "#3b82f6",
        AccountType::AssuranceVie => "#8b5cf6",
        AccountType::LivretA | AccountType::Ldds | AccountType::Lep => "#f59e0b",
        _ => "#16a34a",
    }
}

// --- status ----------------------------------------------------------------------------

pub async fn get_status(state: &AppState, member_id: i64) -> AppResult<SessionStatusResponse> {
    Ok(template().find(state, member_id).await?.map_or_else(
        || SessionStatusResponse {
            is_active: false,
            sync_status: SidecarSyncStatus::Idle,
            last_sync_started_at: None,
            last_sync_completed_at: None,
            last_sync_error: None,
        },
        |s| to_status(&s),
    ))
}

/// Forgets the stored session in Picsou only and cancels any login in flight.
pub async fn clear_session(state: &AppState, member_id: i64) -> AppResult<bool> {
    {
        let logins = logins(state);
        let _write = logins.write_lock().await;
        logins.forget_member(member_id);
    }
    template().clear(state, member_id).await
}

pub async fn recover_interrupted_syncs(state: &AppState) -> sqlx::Result<u64> {
    template().recover_interrupted(state).await
}

/// The daily scheduler's entry.
pub async fn resync_reporting(state: &AppState, member_id: i64) -> SourceSyncResult {
    template()
        .resync_reporting(member_id, SOURCE, get_status(state, member_id), || async {
            queue_sync(state, member_id).await.map(|_| ())
        })
        .await
}
