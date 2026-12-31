use exa_core::ipc_bus::{IpcRequest, IpcResult, call, call_typed};
use exa_core::item_snapshot::ItemSnapshot;
use exa_core::money::Money;
use exa_core::uuid::ExaUuid;
use serde::{Deserialize, Serialize};

use crate::config::EconomyIntegrationConfig;

// ============================================================================
// Контракты IPC v2 для ExaEconomy (порядок полей строго совпадает с ExaEconomy)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BalanceReq {
    player: ExaUuid,
    currency: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BalanceResp {
    pub balance_minor: i64,
    pub frozen: bool,
    pub formatted: String,
}

impl IpcRequest for BalanceReq {
    const OP: &'static str = "eco.balance";
    type Response = BalanceResp;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HasReq {
    player: ExaUuid,
    amount_minor: i64,
    currency: Option<String>,
}

impl IpcRequest for HasReq {
    const OP: &'static str = "eco.has";
    type Response = bool;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MutateReq {
    player: ExaUuid,
    amount_minor: i64,
    reason: String,
    idempotency_key: Option<String>,
    currency: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutateResp {
    pub tx_id: u64,
    pub new_balance_minor: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeliverItemReq {
    player: ExaUuid,
    item: ItemSnapshot,
    note: String,
}

impl IpcRequest for DeliverItemReq {
    const OP: &'static str = "eco.mailbox.deliver_item";
    type Response = u64;
}

/// Парсит строковую денежную сумму в точные минорные единицы `Money` без `f64`.
#[must_use]
pub fn parse_money_amount(
    raw: &str,
    cfg: &EconomyIntegrationConfig,
    currency: Option<&str>,
) -> Option<Money> {
    let decimals = cfg.decimals_for(currency);
    let money = Money::parse_decimal(raw.trim(), decimals)?;
    if money.is_positive() {
        Some(money)
    } else {
        None
    }
}

/// Запрашивает текущий баланс игрока через `ExaEconomy` IPC v2 (`eco.balance`).
pub async fn eco_balance(
    cfg: &EconomyIntegrationConfig,
    player: ExaUuid,
    currency: Option<String>,
) -> IpcResult<BalanceResp> {
    let req = BalanceReq { player, currency };
    call_typed::<BalanceReq>(&cfg.plugin_name, &req).await
}

/// Проверяет, достаточно ли средств у игрока через `ExaEconomy` IPC v2 (`eco.has`).
pub async fn eco_has(
    cfg: &EconomyIntegrationConfig,
    player: ExaUuid,
    amount: Money,
    currency: Option<String>,
) -> IpcResult<bool> {
    let req = HasReq {
        player,
        amount_minor: amount.minor(),
        currency,
    };
    call_typed::<HasReq>(&cfg.plugin_name, &req).await
}

/// Списывает средства со счёта игрока через `ExaEconomy` IPC v2 (`eco.withdraw`).
pub async fn eco_withdraw(
    cfg: &EconomyIntegrationConfig,
    player: ExaUuid,
    amount: Money,
    currency: Option<String>,
    reason: String,
    idempotency_key: Option<String>,
) -> IpcResult<MutateResp> {
    let req = MutateReq {
        player,
        amount_minor: amount.minor(),
        reason,
        idempotency_key,
        currency,
    };
    call::<MutateReq, MutateResp>(&cfg.plugin_name, "eco.withdraw", &req).await
}

/// Начисляет средства на счёт игрока через `ExaEconomy` IPC v2 (`eco.deposit`).
pub async fn eco_deposit(
    cfg: &EconomyIntegrationConfig,
    player: ExaUuid,
    amount: Money,
    currency: Option<String>,
    reason: String,
    idempotency_key: Option<String>,
) -> IpcResult<MutateResp> {
    let req = MutateReq {
        player,
        amount_minor: amount.minor(),
        reason,
        idempotency_key,
        currency,
    };
    call::<MutateReq, MutateResp>(&cfg.plugin_name, "eco.deposit", &req).await
}

/// Отправляет предмет в почтовый ящик `ExaEconomy` (`eco.mailbox.deliver_item`).
pub async fn eco_deliver_item(
    cfg: &EconomyIntegrationConfig,
    player: ExaUuid,
    item: ItemSnapshot,
    note: String,
) -> IpcResult<u64> {
    let req = DeliverItemReq { player, item, note };
    call_typed::<DeliverItemReq>(&cfg.plugin_name, &req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_money_amount_respects_currency_decimals() {
        let mut cfg = EconomyIntegrationConfig::default();
        cfg.currency_decimals.insert("gems".to_owned(), 0);

        assert_eq!(parse_money_amount("50", &cfg, None), Some(Money(5000)));
        assert_eq!(parse_money_amount("12.5", &cfg, None), Some(Money(1250)));
        assert_eq!(parse_money_amount("10", &cfg, Some("gems")), Some(Money(10)));
        assert_eq!(parse_money_amount("10.5", &cfg, Some("gems")), None);
        assert_eq!(parse_money_amount("0", &cfg, None), None);
        assert_eq!(parse_money_amount("-5", &cfg, None), None);
    }
}
