//! The life-insurance contracts of a Louve Invest portfolio, one ASSURANCE_VIE account each.
//!
//! The units are holdings valued by Louve; they must add up to the contract's value or that
//! contract is not written. The account's cost basis is the contract's (paid in minus withdrawn);
//! each line keeps the cost Louve implies (value minus its gain), as Louve's own pages show it,
//! even though the lines' costs need not add up to the contract's.
//!
//! The live account carrying the contract's external id is updated; a soft-deleted one stops the
//! sync from bringing it back; otherwise a single contract adopts the one matching manual account
//! without holdings; matching accounts that cannot be adopted leave the contract unwritten, since a
//! new account beside them would count it twice. Logs carry no figure.

use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, Utc};
use regex::Regex;
use rust_decimal::Decimal;

use super::adapter::{Contract, ContractLine};
use super::error::{Failure, LouveResult};
use crate::AppState;
use crate::connectors::corum::scpi_funds::normalize;
use crate::db::DbHandle;
use crate::ledger::accounts::{self, NewAccount};
use crate::ledger::decimal::{HALF_UP, divide};
use crate::ledger::model::{Account, AccountType, HoldingDraft, LOUVE_LIFE_EXTERNAL_ID_PREFIX};
use crate::ledger::sidecar::SidecarErrorCode;
use crate::ledger::sync_values::lines_close;
use crate::ledger::valuation::{self, SnapshotContext};
use crate::ledger::{holdings, snapshots};

const PROVIDER: &str = "Louve Invest";
const DEFAULT_NAME: &str = "Louve Invest";
const ACCOUNT_COLOR: &str = "#8b5cf6";
const TICKER_PREFIX: &str = "LOUVE-LIFE-";
const NAME_MAX: usize = 100;
const UNIT_PRICE_SCALE: u32 = 8;

static IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$").expect("valid regex"));

/// A contract checked and ready to write.
#[derive(Debug)]
pub struct LifeAccount {
    external_id: String,
    name: String,
    opened_at: Option<NaiveDate>,
    value: Decimal,
    invested: Option<Decimal>,
    lines: Vec<Line>,
}

#[derive(Debug)]
struct Line {
    ticker: String,
    name: String,
    quantity: Decimal,
    value: Decimal,
    cost: Option<Decimal>,
}

fn invalid(message: &str) -> Failure {
    Failure::sync(SidecarErrorCode::InvalidData, message)
}

fn truncate(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn identifier(value: Option<&str>) -> Option<&str> {
    value.filter(|v| IDENTIFIER.is_match(v))
}

fn negative(value: Decimal) -> bool {
    value.is_sign_negative() && !value.is_zero()
}

/// The contracts that can be written, and the first refusal among the others. A refused contract
/// keeps what it had; it stops neither the SCPI shares nor the other contracts.
#[derive(Debug)]
pub struct Mapped {
    pub accounts: Vec<LifeAccount>,
    pub refused: Option<Failure>,
}

pub fn map(contracts: &[Contract]) -> Mapped {
    let mut seen = HashSet::new();
    let mut mapped = Mapped {
        accounts: Vec::with_capacity(contracts.len()),
        refused: None,
    };
    for contract in contracts {
        // A contract still being opened has no value and no unit yet.
        if contract.current_value.is_none_or(|v| v.is_zero())
            && contract.lines.as_ref().is_none_or(Vec::is_empty)
        {
            tracing::info!("Louve Invest lists a contract holding nothing, left untouched");
            continue;
        }
        match map_contract(contract) {
            Ok(account) if seen.insert(account.external_id.clone()) => {
                mapped.accounts.push(account);
            }
            Ok(_) => {
                mapped
                    .refused
                    .get_or_insert_with(|| invalid("Louve Invest returned a duplicate contract"));
            }
            Err(failure) => {
                mapped.refused.get_or_insert(failure);
            }
        }
    }
    mapped
}

fn map_contract(contract: &Contract) -> LouveResult<LifeAccount> {
    let id = identifier(contract.contract_id.as_deref())
        .ok_or_else(|| invalid("Louve Invest returned a contract without a usable id"))?;
    let incomplete = |message: &str| Failure::sync(SidecarErrorCode::PortfolioIncomplete, message);
    let value = contract
        .current_value
        .filter(|v| !negative(*v))
        .ok_or_else(|| incomplete("Louve Invest returned no valid contract value"))?;
    let lines = contract
        .lines
        .as_deref()
        .ok_or_else(|| incomplete("Louve Invest returned a contract without its lines"))?;
    let lines = map_lines(lines)?;
    let computed: Decimal = lines.iter().map(|l| l.value).sum();
    if !lines_close(computed, value, line_count(&lines)) {
        return Err(incomplete(
            "The Louve Invest contract lines do not add up to the contract value",
        ));
    }
    // Without both figures, or with more taken out than put in, there is no cost basis.
    let invested = match (contract.invested, contract.withdrawn) {
        (Some(paid), Some(withdrawn)) => Some(paid - withdrawn).filter(|v| !negative(*v)),
        _ => None,
    };
    Ok(LifeAccount {
        external_id: format!("{LOUVE_LIFE_EXTERNAL_ID_PREFIX}{id}"),
        name: truncate(contract.name.as_deref().unwrap_or(DEFAULT_NAME), NAME_MAX),
        opened_at: contract.opened_at,
        value,
        invested,
        lines,
    })
}

fn line_count(lines: &[Line]) -> i32 {
    i32::try_from(lines.len()).unwrap_or(i32::MAX)
}

fn map_lines(lines: &[ContractLine]) -> LouveResult<Vec<Line>> {
    let mut tickers = HashSet::new();
    let mut mapped = Vec::with_capacity(lines.len());
    for line in lines {
        let unit = identifier(line.unit_id.as_deref())
            .ok_or_else(|| invalid("Louve Invest returned a contract line without a usable id"))?;
        let ticker = format!("{TICKER_PREFIX}{}", unit.to_uppercase());
        if !tickers.insert(ticker.clone()) {
            return Err(invalid("Louve Invest returned a duplicate contract line"));
        }
        let (Some(quantity), Some(value)) = (line.share_count, line.value) else {
            return Err(invalid("Louve Invest returned an incomplete contract line"));
        };
        if negative(quantity) || negative(value) {
            return Err(invalid("Louve Invest returned a negative contract line"));
        }
        mapped.push(Line {
            ticker,
            name: truncate(line.name.as_deref().unwrap_or(unit), NAME_MAX),
            quantity,
            value,
            cost: line.gain.map(|gain| value - gain).filter(|c| !negative(*c)),
        });
    }
    Ok(mapped)
}

pub async fn write(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    member_id: i64,
    contracts: &[LifeAccount],
    synced_at: DateTime<Utc>,
) -> LouveResult<()> {
    for contract in contracts {
        write_contract(state, conn, member_id, contract, contracts.len(), synced_at).await?;
    }
    Ok(())
}

async fn write_contract(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    member_id: i64,
    contract: &LifeAccount,
    contract_count: usize,
    synced_at: DateTime<Utc>,
) -> LouveResult<()> {
    let now = state.clock.now();
    let linked =
        accounts::find_by_external_id_and_member(&mut *conn, &contract.external_id, member_id)
            .await?;
    let mut account = match linked {
        Some(linked) => linked,
        None => {
            if accounts::exists_soft_deleted_by_external_id(
                &mut *conn,
                &contract.external_id,
                member_id,
            )
            .await?
            {
                tracing::info!("Louve Invest skipped a deleted contract (member={member_id})");
                return Ok(());
            }
            // A contract still being opened holds nothing yet.
            if contract.value.is_zero() && contract.lines.is_empty() {
                return Ok(());
            }
            let candidates = adoption_candidates(conn, member_id, &contract.name).await?;
            match candidates.as_slice() {
                [] => {
                    let mut draft = NewAccount::new(
                        member_id,
                        contract.name.clone(),
                        AccountType::AssuranceVie,
                    );
                    draft.color = ACCOUNT_COLOR.to_owned();
                    accounts::insert(&mut *conn, &draft, now).await?
                }
                [only]
                    if contract_count == 1
                        && holdings::find_by_account(&mut *conn, only.id)
                            .await?
                            .is_empty() =>
                {
                    only.clone()
                }
                _ => {
                    tracing::warn!(
                        "A manual account matching a Louve Invest contract cannot be adopted, \
                         contract not written (member={member_id}; matches={})",
                        candidates.len()
                    );
                    return Ok(());
                }
            }
        }
    };

    account.external_account_id = Some(contract.external_id.clone());
    account.provider = Some(PROVIDER.to_owned());
    account.currency = "EUR".to_owned();
    account.is_manual = false;
    account.current_balance = contract.value;
    account.cash_balance = Some(Decimal::ZERO);
    account.last_synced_at = Some(synced_at);
    account.provider_invested_eur = contract.invested;
    // The member's own date wins: it may be the one their paperwork carries.
    if account.opened_at.is_none() {
        account.opened_at = contract.opened_at;
    }
    let saved = accounts::update(&mut *conn, &account, now).await?;

    let drafts: Vec<HoldingDraft> = contract
        .lines
        .iter()
        .map(|line| to_holding(line, synced_at))
        .collect();
    holdings::replace_all(&mut *conn, saved.id, &drafts, now).await?;

    let today = state.clock.today();
    match contract.invested {
        Some(invested) => {
            snapshots::upsert(&mut *conn, saved.id, contract.value, invested, today, now).await?;
        }
        None => {
            let ctx = SnapshotContext {
                prices: &*state.ledger.prices,
                today,
                now,
            };
            valuation::upsert_snapshot(&mut *conn, &ctx, &saved, contract.value, today).await?;
        }
    }
    Ok(())
}

fn to_holding(line: &Line, synced_at: DateTime<Utc>) -> HoldingDraft {
    let per_unit = |amount: Decimal| {
        (line.quantity > Decimal::ZERO)
            .then(|| divide(amount, line.quantity, UNIT_PRICE_SCALE, HALF_UP))
    };
    HoldingDraft {
        ticker: line.ticker.clone(),
        name: Some(line.name.clone()),
        quantity: line.quantity,
        average_buy_in: line.cost.and_then(per_unit),
        current_price: per_unit(line.value),
        quote_currency: Some("EUR".to_owned()),
        provider_value_eur: Some(line.value),
        provider_price_date: None,
        provider_pnl_eur: line.cost.map(|cost| line.value - cost),
        last_synced_at: Some(synced_at),
        provider_wealth_tier: None,
        // No ISIN: a market quote would replace the insurer's own value of the unit.
        isin: None,
    }
}

/// Manual, unlinked assurance-vie accounts named as the contract or filed under Louve Invest.
async fn adoption_candidates(
    conn: &mut DbHandle<'_>,
    member_id: i64,
    name: &str,
) -> sqlx::Result<Vec<Account>> {
    let wanted = normalize(name);
    Ok(accounts::find_all_by_member(&mut *conn, member_id)
        .await?
        .into_iter()
        .filter(|a| {
            a.account_type == AccountType::AssuranceVie
                && a.is_manual
                && a.external_account_id.is_none()
                && (normalize(&a.name) == wanted
                    || a.provider
                        .as_deref()
                        .is_some_and(|p| p.trim().eq_ignore_ascii_case(PROVIDER)))
        })
        .collect())
}
