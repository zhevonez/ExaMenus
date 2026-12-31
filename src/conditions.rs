use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use exa_core::item_snapshot::normalize_item_key;
use exa_core::placeholders::{PlaceholderSnapshot, extract_placeholders};
use exa_core::uuid::ExaUuid;
use pumpkin_plugin_api::player::Player;

use crate::config::EconomyIntegrationConfig;
use crate::cooldown_store::ButtonCooldownStore;
use crate::eco_ipc::{eco_balance, eco_has, parse_money_amount};
use crate::schema::{CompareOp, RequirementBlock, RequirementDef, RequirementKind, RequirementMode};

/// Кэш балансов за один кадр рендера меню (`currency -> Some(balance_minor)`).
/// Снижает N IPC-запросов `has_money` по кнопкам до 1 вызова `eco.balance` на валюту.
#[derive(Default)]
pub struct FrameBalanceCache {
    balances: Mutex<HashMap<Option<String>, Option<i64>>>,
}

impl FrameBalanceCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, currency: &Option<String>) -> Option<Option<i64>> {
        let map = self.balances.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(currency).copied()
    }

    fn insert(&self, currency: Option<String>, balance: Option<i64>) {
        let mut map = self.balances.lock().unwrap_or_else(PoisonError::into_inner);
        map.insert(currency, balance);
    }
}

/// Контекст вычисления условий для конкретного игрока и кадра плейсхолдеров.
pub struct ConditionEvalContext<'a> {
    pub player: &'a Player,
    pub player_uuid: ExaUuid,
    pub snapshot: &'a PlaceholderSnapshot,
    pub eco_cfg: &'a EconomyIntegrationConfig,
    pub button_cooldowns: &'a ButtonCooldownStore,
    pub balance_cache: Option<&'a FrameBalanceCache>,
}

/// Асинхронно вычисляет блок условий (`all` / `any`). Пустой блок всегда возвращает `true`.
pub async fn evaluate_block(block: &RequirementBlock, ctx: &ConditionEvalContext<'_>) -> bool {
    if block.requirements.is_empty() {
        return true;
    }

    match block.mode {
        RequirementMode::All => {
            for req in &block.requirements {
                if !evaluate_one(req, ctx).await {
                    return false;
                }
            }
            true
        }
        RequirementMode::Any => {
            for req in &block.requirements {
                if evaluate_one(req, ctx).await {
                    return true;
                }
            }
            false
        }
    }
}

async fn evaluate_one(req: &RequirementDef, ctx: &ConditionEvalContext<'_>) -> bool {
    let passed = match &req.kind {
        RequirementKind::HasPermission { permission } => {
            let perm = ctx.snapshot.apply(permission);
            let trimmed = perm.trim();
            if trimmed.is_empty() {
                false
            } else {
                ctx.player.has_permission(trimmed.to_owned()).await
            }
        }
        RequirementKind::HasMoney { amount, currency } => {
            let resolved_amount = ctx.snapshot.apply(amount);
            let resolved_cur = currency
                .as_deref()
                .map(|c| ctx.snapshot.apply(c))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            match parse_money_amount(&resolved_amount, ctx.eco_cfg, resolved_cur.as_deref()) {
                Some(money) => {
                    if let Some(cache) = ctx.balance_cache {
                        let cached = match cache.get(&resolved_cur) {
                            Some(val) => val,
                            None => {
                                let fetched = eco_balance(
                                    ctx.eco_cfg,
                                    ctx.player_uuid,
                                    resolved_cur.clone(),
                                )
                                .await
                                .ok()
                                .map(|resp| resp.balance_minor);
                                cache.insert(resolved_cur.clone(), fetched);
                                fetched
                            }
                        };
                        match cached {
                            Some(bal) => bal >= money.minor(),
                            None => eco_has(ctx.eco_cfg, ctx.player_uuid, money, resolved_cur)
                                .await
                                .unwrap_or(false),
                        }
                    } else {
                        eco_has(ctx.eco_cfg, ctx.player_uuid, money, resolved_cur)
                            .await
                            .unwrap_or(false)
                    }
                }
                None => false,
            }
        }
        RequirementKind::HasItem { material, amount } => {
            let resolved_mat = ctx.snapshot.apply(material);
            let key = normalize_item_key(&resolved_mat);
            let inv = ctx.player.get_inventory().as_inventory();
            inv.count_item(&key) >= *amount
        }
        RequirementKind::HasExp { levels, points } => {
            let lvl_ok = match levels {
                Some(need) => ctx.player.get_experience_level() >= *need,
                None => true,
            };
            let pts_ok = match points {
                Some(need) => ctx.player.get_experience_points() >= *need,
                None => true,
            };
            lvl_ok && pts_ok
        }
        RequirementKind::HasAdvancement { advancement } => {
            let resolved = ctx.snapshot.apply(advancement);
            let trimmed = resolved.trim();
            if trimmed.is_empty() {
                false
            } else {
                ctx.player.has_advancement(trimmed)
            }
        }
        RequirementKind::OnCooldown { key } => {
            let resolved = ctx.snapshot.apply(key);
            let trimmed = resolved.trim();
            if trimmed.is_empty() {
                false
            } else {
                ctx.button_cooldowns
                    .remaining(ctx.player_uuid, trimmed)
                    .is_some()
            }
        }
        RequirementKind::StringEquals { input, output } => {
            ctx.snapshot.apply(input) == ctx.snapshot.apply(output)
        }
        RequirementKind::StringEqualsIgnoreCase { input, output } => {
            ctx.snapshot.apply(input).to_lowercase() == ctx.snapshot.apply(output).to_lowercase()
        }
        RequirementKind::StringContains { input, output } => {
            ctx.snapshot.apply(input).contains(&ctx.snapshot.apply(output))
        }
        RequirementKind::Compare { left, op, right } => {
            compare_numeric_strings(&ctx.snapshot.apply(left), *op, &ctx.snapshot.apply(right))
        }
    };

    if req.invert { !passed } else { passed }
}

/// Сравнивает две строковых числовых величины (`i64` fast-path + `f64` fallback).
#[must_use]
pub fn compare_numeric_strings(left: &str, op: CompareOp, right: &str) -> bool {
    let l_clean = clean_number_str(left);
    let r_clean = clean_number_str(right);

    if let (Ok(li), Ok(ri)) = (l_clean.parse::<i64>(), r_clean.parse::<i64>()) {
        return match op {
            CompareOp::Eq => li == ri,
            CompareOp::Ne => li != ri,
            CompareOp::Gt => li > ri,
            CompareOp::Ge => li >= ri,
            CompareOp::Lt => li < ri,
            CompareOp::Le => li <= ri,
        };
    }

    let (Ok(lf), Ok(rf)) = (l_clean.parse::<f64>(), r_clean.parse::<f64>()) else {
        return false;
    };
    if !lf.is_finite() || !rf.is_finite() {
        return false;
    }

    const EPS: f64 = 1e-9;
    match op {
        CompareOp::Eq => (lf - rf).abs() <= EPS,
        CompareOp::Ne => (lf - rf).abs() > EPS,
        CompareOp::Gt => lf > rf + EPS,
        CompareOp::Ge => lf + EPS >= rf,
        CompareOp::Lt => lf + EPS < rf,
        CompareOp::Le => lf <= rf + EPS,
    }
}

fn clean_number_str(raw: &str) -> String {
    raw.trim().replace([',', ' ', '_'], "")
}

/// Статическая валидация одного условия для `/em validate`.
#[must_use]
pub fn validate_requirement(
    req: &RequirementDef,
    eco_cfg: &EconomyIntegrationConfig,
) -> Vec<String> {
    let mut errors = Vec::new();
    match &req.kind {
        RequirementKind::HasPermission { permission } => {
            if permission.trim().is_empty() {
                errors.push("has_permission: 'permission' cannot be empty".to_owned());
            }
        }
        RequirementKind::HasMoney { amount, currency } => {
            let trimmed = amount.trim();
            if trimmed.is_empty() {
                errors.push("has_money: 'amount' cannot be empty".to_owned());
            } else if !trimmed.contains('%')
                && parse_money_amount(trimmed, eco_cfg, currency.as_deref()).is_none()
            {
                errors.push(format!(
                    "has_money: invalid positive decimal amount '{trimmed}'"
                ));
            }
        }
        RequirementKind::HasItem { material, amount } => {
            if material.trim().is_empty() {
                errors.push("has_item: 'material' cannot be empty".to_owned());
            }
            if *amount == 0 {
                errors.push("has_item: 'amount' must be >= 1".to_owned());
            }
        }
        RequirementKind::HasExp { levels, points } => {
            if levels.is_none() && points.is_none() {
                errors.push("has_exp: specify 'levels' and/or 'points'".to_owned());
            }
            if levels.is_some_and(|v| v < 0) || points.is_some_and(|v| v < 0) {
                errors.push("has_exp: levels/points cannot be negative".to_owned());
            }
        }
        RequirementKind::HasAdvancement { advancement } => {
            if advancement.trim().is_empty() {
                errors.push("has_advancement: 'advancement' cannot be empty".to_owned());
            }
        }
        RequirementKind::OnCooldown { key } => {
            if key.trim().is_empty() {
                errors.push("on_cooldown: 'key' cannot be empty".to_owned());
            }
        }
        RequirementKind::StringEquals { .. }
        | RequirementKind::StringEqualsIgnoreCase { .. }
        | RequirementKind::StringContains { .. } => {}
        RequirementKind::Compare { left, right, .. } => {
            if left.trim().is_empty() || right.trim().is_empty() {
                errors.push("compare: 'left' and 'right' cannot be empty".to_owned());
            }
        }
    }
    errors
}

/// Собирает все `%placeholder%` ключи из блока условий и его `deny_actions`.
pub fn collect_block_placeholders(block: &RequirementBlock, out: &mut Vec<String>) {
    for req in &block.requirements {
        match &req.kind {
            RequirementKind::HasPermission { permission } => {
                out.extend(extract_placeholders(permission));
            }
            RequirementKind::HasMoney { amount, currency } => {
                out.extend(extract_placeholders(amount));
                if let Some(cur) = currency {
                    out.extend(extract_placeholders(cur));
                }
            }
            RequirementKind::HasItem { material, .. } => {
                out.extend(extract_placeholders(material));
            }
            RequirementKind::HasExp { .. } => {}
            RequirementKind::HasAdvancement { advancement } => {
                out.extend(extract_placeholders(advancement));
            }
            RequirementKind::OnCooldown { key } => {
                out.extend(extract_placeholders(key));
            }
            RequirementKind::StringEquals { input, output }
            | RequirementKind::StringEqualsIgnoreCase { input, output }
            | RequirementKind::StringContains { input, output } => {
                out.extend(extract_placeholders(input));
                out.extend(extract_placeholders(output));
            }
            RequirementKind::Compare { left, right, .. } => {
                out.extend(extract_placeholders(left));
                out.extend(extract_placeholders(right));
            }
        }
    }
    for action in &block.deny_actions {
        out.extend(extract_placeholders(action));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_comparison_handles_integers_and_floats() {
        assert!(compare_numeric_strings("100", CompareOp::Ge, "50"));
        assert!(compare_numeric_strings("1,250.50", CompareOp::Eq, "1250.5"));
        assert!(compare_numeric_strings("10", CompareOp::Lt, "20"));
        assert!(!compare_numeric_strings("abc", CompareOp::Eq, "10"));
        assert!(compare_numeric_strings("42", CompareOp::Ne, "43"));
    }

    #[test]
    fn requirement_validation_catches_bad_configs() {
        let cfg = EconomyIntegrationConfig::default();

        let bad_money = RequirementDef {
            invert: false,
            kind: RequirementKind::HasMoney {
                amount: "-10".to_owned(),
                currency: None,
            },
        };
        assert!(!validate_requirement(&bad_money, &cfg).is_empty());

        let dyn_money = RequirementDef {
            invert: false,
            kind: RequirementKind::HasMoney {
                amount: "%price%".to_owned(),
                currency: None,
            },
        };
        assert!(validate_requirement(&dyn_money, &cfg).is_empty());

        let bad_exp = RequirementDef {
            invert: false,
            kind: RequirementKind::HasExp {
                levels: None,
                points: None,
            },
        };
        assert!(!validate_requirement(&bad_exp, &cfg).is_empty());

        let bad_cd = RequirementDef {
            invert: false,
            kind: RequirementKind::OnCooldown {
                key: "   ".to_owned(),
            },
        };
        assert!(!validate_requirement(&bad_cd, &cfg).is_empty());
    }
}
