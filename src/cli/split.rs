use std::path::PathBuf;

use clap::Args;
use serde::Serialize;

use crate::client::{
    CopilotClient, SplitTransactionResult, Transaction, split_transaction_variables,
};
use crate::types::{AccountId, CategoryId, ItemId, TransactionId};

use super::{
    Cli, OutputFormat, TransactionField, category_name_map, confirm_write, find_category_by_name,
    flatten_categories_for_lookup, render_transactions_table, require_item_and_account,
    resolve_transactions_by_ids,
};

#[derive(Debug, Clone, Args)]
#[command(group(
    clap::builder::ArgGroup::new("split_spec")
        .required(true)
        .args(["parts", "even"])
))]
pub struct TransactionsSplitArgs {
    /// For `split`, the transaction to split. For `split-edit`, the split
    /// transaction or any one of its parts.
    pub id: TransactionId,

    /// One split part as AMOUNT[:CATEGORY[:NAME]] (repeat for each part).
    ///
    /// AMOUNT is a dollar amount (`40`, `12.50`), a percentage of the
    /// total (`25%`), or `rest` for whatever is left over. Amounts are
    /// magnitudes; each part takes the sign of the total. CATEGORY is a
    /// category name or id; NAME overrides the merchant name. For `split`
    /// both default to the original transaction's; for `split-edit` they
    /// default to the current part in the same position.
    #[arg(long = "part", value_name = "AMOUNT[:CATEGORY[:NAME]]")]
    pub parts: Vec<String>,

    /// Split evenly into N parts.
    #[arg(long, value_name = "N", conflicts_with = "parts")]
    pub even: Option<u32>,

    /// Resolve transaction metadata from a prior JSON export instead of the live 5,000-row window.
    #[arg(long, value_name = "FILE")]
    pub context_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct TransactionsSplitShowArgs {
    /// The split transaction or any one of its parts.
    pub id: TransactionId,

    /// Resolve transaction metadata from a prior JSON export instead of the live 5,000-row window.
    #[arg(long, value_name = "FILE")]
    pub context_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AmountSpec {
    Cents(i64),
    /// Basis points of the total (25% = 2500).
    Percent(i64),
    Rest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PartSpec {
    amount: AmountSpec,
    category: Option<String>,
    name: Option<String>,
}

/// One element of `SplitTransactionInput`. `id` is set only for a part that already exists.
#[derive(Debug, Clone, Serialize)]
pub(super) struct SplitPart {
    /// Signed, in cents.
    #[serde(skip)]
    cents: i64,
    amount: f64,
    #[serde(rename = "categoryId")]
    category_id: String,
    date: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<TransactionId>,
}

/// Defaults for one part position: its existing id (when editing) and its
/// category, name and date if the user gives none.
#[derive(Debug, Clone)]
struct PartDefaults {
    id: Option<TransactionId>,
    category_id: String,
    name: String,
    date: String,
}

/// What a split writes to: the transaction the parts hang off and their total.
struct SplitTarget {
    parent_id: TransactionId,
    label: String,
    item_id: ItemId,
    account_id: AccountId,
    total_cents: i64,
    /// Current parts, in position order. Empty for a new split.
    existing: Vec<Transaction>,
    /// Defaults for positions past the existing parts.
    fallback: PartDefaults,
}

impl SplitTarget {
    fn defaults_for(&self, index: usize) -> PartDefaults {
        match self.existing.get(index) {
            Some(t) => PartDefaults {
                id: Some(t.id.clone()),
                category_id: t
                    .category_id
                    .as_ref()
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
                name: t.name.clone().unwrap_or_default(),
                date: t.date.clone().unwrap_or_else(|| self.fallback.date.clone()),
            },
            None => self.fallback.clone(),
        }
    }
}

fn parse_specs(args: &TransactionsSplitArgs) -> anyhow::Result<Vec<PartSpec>> {
    let specs = match args.even {
        Some(n) => even_specs(n)?,
        None => args
            .parts
            .iter()
            .map(|s| parse_part(s))
            .collect::<anyhow::Result<Vec<_>>>()?,
    };
    if specs.len() < 2 {
        anyhow::bail!("a split needs at least 2 parts (got {})", specs.len());
    }
    Ok(specs)
}

pub(super) fn run_split(
    cli: &Cli,
    client: &CopilotClient,
    args: TransactionsSplitArgs,
) -> anyhow::Result<()> {
    let specs = parse_specs(&args)?;

    // Copilot drops a split transaction from the feed, so check before resolving it.
    ensure_not_already_split(client, &args.id)?;
    let parent = resolve_transactions_by_ids(
        client,
        std::slice::from_ref(&args.id),
        args.context_file.as_ref(),
    )?
    .pop()
    .ok_or_else(|| anyhow::anyhow!("transaction {} not found", args.id))?;

    if let Some(pid) = parent.parent_id.as_ref() {
        anyhow::bail!(
            "transaction {} is already one part of split transaction {pid}; use `transactions split-edit {pid}`",
            parent.id
        );
    }

    let (item_id, account_id) = require_item_and_account(&parent)?;
    let total_cents = amount_cents(&parent)?;
    if total_cents == 0 {
        anyhow::bail!(
            "transaction {} has a zero amount; nothing to split",
            parent.id
        );
    }
    let date = parent
        .date
        .clone()
        .ok_or_else(|| anyhow::anyhow!("transaction {} has no date", parent.id))?;
    let target = SplitTarget {
        parent_id: parent.id.clone(),
        label: parent.name.clone().unwrap_or_default(),
        item_id,
        account_id,
        total_cents,
        existing: Vec::new(),
        fallback: PartDefaults {
            id: None,
            category_id: parent
                .category_id
                .as_ref()
                .map(|c| c.to_string())
                .unwrap_or_default(),
            name: parent.name.clone().unwrap_or_default(),
            date,
        },
    };

    let parts = build_parts(client, &target, &specs)?;
    if cli.dry_run {
        return print_dry_run(cli, client, &target, &parts);
    }
    confirm_write(
        cli,
        &format!(
            "Split {} ({} {}) into {}",
            target.parent_id,
            target.label,
            format_cents(total_cents),
            describe_parts(&parts)
        ),
    )?;
    write_split(cli, client, &target, &parts)
}

pub(super) fn run_split_edit(
    cli: &Cli,
    client: &CopilotClient,
    args: TransactionsSplitArgs,
) -> anyhow::Result<()> {
    let specs = parse_specs(&args)?;
    let target = load_split(client, &args.id, args.context_file.as_ref())?;
    let parts = build_parts(client, &target, &specs)?;

    if cli.dry_run {
        return print_dry_run(cli, client, &target, &parts);
    }
    let removed = removed_parts(&target, &parts);
    confirm_write(
        cli,
        &format!(
            "Change split {} ({} {}) from {} to {}{}",
            target.parent_id,
            target.label,
            format_cents(target.total_cents),
            describe_existing(&target.existing),
            describe_parts(&parts),
            if removed.is_empty() {
                String::new()
            } else {
                format!(" (removes {} part(s))", removed.len())
            }
        ),
    )?;
    write_split(cli, client, &target, &parts)
}

pub(super) fn run_split_show(
    cli: &Cli,
    client: &CopilotClient,
    args: TransactionsSplitShowArgs,
) -> anyhow::Result<()> {
    let target = load_split(client, &args.id, args.context_file.as_ref())?;
    match cli.output {
        OutputFormat::Json => {
            let out = SplitShowJson {
                parent_id: &target.parent_id,
                total: cents_to_decimal(target.total_cents),
                parts: &target.existing,
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        OutputFormat::Table => {
            println!(
                "{} ({} {}) is split into {} parts:",
                target.parent_id,
                target.label,
                format_cents(target.total_cents),
                target.existing.len()
            );
            let names = category_name_map(client).ok();
            render_transactions_table(cli, &target.existing, RESULT_FIELDS, names.as_ref())
        }
    }
}

#[derive(Serialize)]
struct SplitShowJson<'a> {
    #[serde(rename = "parentId")]
    parent_id: &'a TransactionId,
    total: String,
    parts: &'a [Transaction],
}

const PREVIEW_FIELDS: &[TransactionField] = &[
    TransactionField::Date,
    TransactionField::Name,
    TransactionField::Amount,
    TransactionField::Category,
];

const RESULT_FIELDS: &[TransactionField] = &[
    TransactionField::Date,
    TransactionField::Name,
    TransactionField::Amount,
    TransactionField::Category,
    TransactionField::Id,
];

/// Finds the split that `id` names (the split transaction itself or one of its parts).
fn load_split(
    client: &CopilotClient,
    id: &TransactionId,
    context_file: Option<&PathBuf>,
) -> anyhow::Result<SplitTarget> {
    let mut parent_id = id.clone();
    let mut children = fetch_split_parts(client, id)?;
    if children.is_empty() {
        let t = resolve_transactions_by_ids(client, std::slice::from_ref(id), context_file)?
            .pop()
            .ok_or_else(|| anyhow::anyhow!("transaction {id} not found"))?;
        let Some(pid) = t.parent_id else {
            anyhow::bail!("transaction {id} is not split; use `transactions split {id}`");
        };
        children = fetch_split_parts(client, &pid)?;
        if children.is_empty() {
            anyhow::bail!("could not find the parts of split transaction {pid}");
        }
        parent_id = pid;
    }

    let (item_id, account_id) = require_item_and_account(&children[0])?;
    let mut total_cents = 0i64;
    for c in &children {
        total_cents += amount_cents(c)?;
    }
    let last = children.last().expect("children is non-empty");
    let fallback = PartDefaults {
        id: None,
        category_id: last
            .category_id
            .as_ref()
            .map(|c| c.to_string())
            .unwrap_or_default(),
        name: last.name.clone().unwrap_or_default(),
        date: last.date.clone().unwrap_or_default(),
    };
    Ok(SplitTarget {
        parent_id,
        label: children[0].name.clone().unwrap_or_default(),
        item_id,
        account_id,
        total_cents,
        existing: children,
        fallback,
    })
}

/// The parts of split transaction `id`, ordered by date then id so positions are stable.
fn fetch_split_parts(
    client: &CopilotClient,
    id: &TransactionId,
) -> anyhow::Result<Vec<Transaction>> {
    let filter = serde_json::json!({ "parentId": id.as_str() });
    let page = client.list_transactions_page(25, None, Some(filter), None)?;
    let mut parts: Vec<Transaction> = page
        .transactions
        .into_iter()
        .filter(|t| t.parent_id.as_ref() == Some(id))
        .collect();
    parts.sort_by(|a, b| (&a.date, a.id.as_str()).cmp(&(&b.date, b.id.as_str())));
    Ok(parts)
}

/// Refuses to split a transaction twice; `split-edit` changes an existing split.
fn ensure_not_already_split(client: &CopilotClient, id: &TransactionId) -> anyhow::Result<()> {
    match fetch_split_parts(client, id) {
        Ok(parts) if parts.is_empty() => Ok(()),
        Ok(parts) => anyhow::bail!(
            "transaction {id} is already split into {} parts; use `transactions split-edit {id}`",
            parts.len()
        ),
        Err(e) => {
            anyhow::bail!("could not check whether {id} is already split, so it was not split: {e}")
        }
    }
}

fn build_parts(
    client: &CopilotClient,
    target: &SplitTarget,
    specs: &[PartSpec],
) -> anyhow::Result<Vec<SplitPart>> {
    let needs_categories = specs.iter().any(|s| s.category.is_some());
    let categories = if needs_categories {
        flatten_categories_for_lookup(&client.list_categories(false, false, false)?)
    } else {
        Vec::new()
    };

    let cents = allocate_cents(target.total_cents, specs)?;
    let mut parts = Vec::with_capacity(specs.len());
    for (i, (spec, c)) in specs.iter().zip(cents).enumerate() {
        let d = target.defaults_for(i);
        let category_id = match spec.category.as_deref() {
            None => d.category_id,
            Some(q) => resolve_category(&categories, q)?.to_string(),
        };
        parts.push(SplitPart {
            cents: c,
            amount: c as f64 / 100.0,
            category_id,
            date: d.date,
            name: spec.name.clone().unwrap_or(d.name),
            id: d.id,
        });
    }
    Ok(parts)
}

fn removed_parts<'a>(target: &'a SplitTarget, parts: &[SplitPart]) -> &'a [Transaction] {
    target.existing.get(parts.len()..).unwrap_or(&[])
}

fn print_dry_run(
    cli: &Cli,
    client: &CopilotClient,
    target: &SplitTarget,
    parts: &[SplitPart],
) -> anyhow::Result<()> {
    let vars = split_transaction_variables(
        &target.item_id,
        &target.account_id,
        &target.parent_id,
        serde_json::to_value(parts)?,
    );
    let removed = removed_parts(target, parts);
    match cli.output {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dryRun": true,
                "operationName": "SplitTransaction",
                "variables": vars,
            }))?
        ),
        OutputFormat::Table => {
            let names = category_name_map(client).ok();
            if target.existing.is_empty() {
                println!(
                    "dry-run: would split {} ({} {}) into {} parts:",
                    target.parent_id,
                    target.label,
                    format_cents(target.total_cents),
                    parts.len()
                );
                let preview = parts_as_transactions(parts, target);
                render_transactions_table(cli, &preview, PREVIEW_FIELDS, names.as_ref())?;
            } else {
                println!(
                    "dry-run: would change split {} ({} {}). Now:",
                    target.parent_id,
                    target.label,
                    format_cents(target.total_cents)
                );
                render_transactions_table(cli, &target.existing, RESULT_FIELDS, names.as_ref())?;
                println!("After (id \"new\" = a part that would be created):");
                let preview = parts_as_transactions(parts, target);
                render_transactions_table(cli, &preview, RESULT_FIELDS, names.as_ref())?;
                if !removed.is_empty() {
                    println!(
                        "Removes: {}",
                        removed
                            .iter()
                            .map(|t| t.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            println!("variables: {}", serde_json::to_string(&vars)?);
        }
    }
    Ok(())
}

fn write_split(
    cli: &Cli,
    client: &CopilotClient,
    target: &SplitTarget,
    parts: &[SplitPart],
) -> anyhow::Result<()> {
    let result = client.split_transaction(
        &target.item_id,
        &target.account_id,
        &target.parent_id,
        serde_json::to_value(parts)?,
    )?;
    render_split_result(cli, client, result)
}

fn describe_parts(parts: &[SplitPart]) -> String {
    parts
        .iter()
        .map(|p| format!("{} [{}]", format_cents(p.cents), p.category_id))
        .collect::<Vec<_>>()
        .join(" + ")
}

fn describe_existing(parts: &[Transaction]) -> String {
    parts
        .iter()
        .map(|t| {
            format!(
                "{} [{}]",
                amount_cents(t).map(format_cents).unwrap_or_default(),
                t.category_id.as_ref().map(|c| c.as_str()).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn render_split_result(
    cli: &Cli,
    client: &CopilotClient,
    result: SplitTransactionResult,
) -> anyhow::Result<()> {
    match cli.output {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        OutputFormat::Table => {
            let children = result.split_transactions.unwrap_or_default();
            if let Some(p) = result.parent_transaction.as_ref() {
                println!(
                    "Split {} ({} {}) into {} parts:",
                    p.id,
                    p.name.as_deref().unwrap_or(""),
                    super::value_to_money_string(p.amount.clone()),
                    children.len()
                );
            }
            let names = category_name_map(client).ok();
            render_transactions_table(cli, &children, RESULT_FIELDS, names.as_ref())
        }
    }
}

fn parts_as_transactions(parts: &[SplitPart], target: &SplitTarget) -> Vec<Transaction> {
    parts
        .iter()
        .map(|p| Transaction {
            id: p.id.clone().unwrap_or_else(|| TransactionId::from("new")),
            date: Some(p.date.clone()),
            name: Some(p.name.clone()),
            amount: Some(serde_json::Value::String(cents_to_decimal(p.cents))),
            item_id: Some(target.item_id.clone()),
            txn_type: None,
            is_reviewed: None,
            category_id: (!p.category_id.is_empty())
                .then(|| CategoryId::from(p.category_id.as_str())),
            account_id: Some(target.account_id.clone()),
            recurring_id: None,
            user_notes: None,
            tags: None,
            parent_id: Some(target.parent_id.clone()),
        })
        .collect()
}

/// Every part is `rest`, so `allocate_cents` spreads the leftover cents and the parts always add up.
fn even_specs(n: u32) -> anyhow::Result<Vec<PartSpec>> {
    if n < 2 {
        anyhow::bail!("--even needs at least 2 parts");
    }
    Ok((0..n)
        .map(|_| PartSpec {
            amount: AmountSpec::Rest,
            category: None,
            name: None,
        })
        .collect())
}

fn parse_part(s: &str) -> anyhow::Result<PartSpec> {
    let mut it = s.splitn(3, ':');
    let amount_raw = it.next().unwrap_or("").trim();
    let category = it
        .next()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let name = it
        .next()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);

    let amount = if amount_raw.eq_ignore_ascii_case("rest") {
        AmountSpec::Rest
    } else if let Some(pct) = amount_raw.strip_suffix('%') {
        let bp = parse_hundredths(pct.trim())
            .ok_or_else(|| anyhow::anyhow!("invalid percentage in --part {s:?}"))?;
        if bp <= 0 || bp > 10_000 {
            anyhow::bail!("percentage in --part {s:?} must be between 0 and 100");
        }
        AmountSpec::Percent(bp)
    } else {
        let cents = parse_hundredths(amount_raw.trim_start_matches('$')).ok_or_else(|| {
            anyhow::anyhow!("invalid amount in --part {s:?} (use e.g. 12.50, 25%, or rest)")
        })?;
        if cents <= 0 {
            anyhow::bail!("amount in --part {s:?} must be greater than zero");
        }
        AmountSpec::Cents(cents)
    };

    Ok(PartSpec {
        amount,
        category,
        name,
    })
}

/// Parses a non-negative decimal with at most two fractional digits into hundredths.
fn parse_hundredths(s: &str) -> Option<i64> {
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return None;
    }
    if frac.len() > 2
        || !whole.chars().all(|c| c.is_ascii_digit())
        || !frac.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let frac: i64 = format!("{frac:0<2}").parse().ok()?;
    whole.checked_mul(100)?.checked_add(frac)
}

fn amount_cents(t: &Transaction) -> anyhow::Result<i64> {
    let raw = match t.amount.as_ref() {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => anyhow::bail!("transaction {} has no amount", t.id),
    };
    let (neg, mag) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.as_str()),
    };
    let cents = parse_hundredths(mag)
        .or_else(|| mag.parse::<f64>().ok().map(|f| (f * 100.0).round() as i64))
        .ok_or_else(|| anyhow::anyhow!("transaction {} has unparseable amount {raw:?}", t.id))?;
    Ok(if neg { -cents } else { cents })
}

/// Turns part specs into signed cent amounts that sum exactly to `parent_cents`.
fn allocate_cents(parent_cents: i64, specs: &[PartSpec]) -> anyhow::Result<Vec<i64>> {
    let total = parent_cents.abs();
    let sign = parent_cents.signum();

    let mut fixed: Vec<Option<i64>> = specs
        .iter()
        .map(|s| match s.amount {
            AmountSpec::Cents(c) => Some(c),
            AmountSpec::Percent(bp) => Some((total * bp + 5_000) / 10_000),
            AmountSpec::Rest => None,
        })
        .collect();

    let assigned: i64 = fixed.iter().flatten().sum();
    let rest_count = fixed.iter().filter(|f| f.is_none()).count() as i64;

    if rest_count == 0 {
        if assigned != total {
            anyhow::bail!(
                "parts add up to {} but the transaction is {} (difference {}); adjust a part or use `rest`",
                format_cents(assigned * sign),
                format_cents(parent_cents),
                format_cents((total - assigned) * sign)
            );
        }
    } else {
        let remaining = total - assigned;
        if remaining < rest_count {
            anyhow::bail!(
                "parts add up to {} of {}, leaving nothing for the `rest` part(s)",
                format_cents(assigned * sign),
                format_cents(parent_cents)
            );
        }
        let base = remaining / rest_count;
        let mut extra = remaining % rest_count;
        for slot in fixed.iter_mut().filter(|f| f.is_none()) {
            let bump = if extra > 0 {
                extra -= 1;
                1
            } else {
                0
            };
            *slot = Some(base + bump);
        }
    }

    let out: Vec<i64> = fixed.into_iter().map(|c| c.unwrap_or(0) * sign).collect();
    if out.contains(&0) {
        anyhow::bail!("a part rounds to $0.00; use a larger amount or percentage");
    }
    Ok(out)
}

fn resolve_category<'a>(
    categories: &'a [(CategoryId, String)],
    query: &str,
) -> anyhow::Result<&'a CategoryId> {
    match categories.iter().find(|(id, _)| id.as_str() == query) {
        Some((id, _)) => Ok(id),
        None => find_category_by_name(categories, query),
    }
}

fn cents_to_decimal(c: i64) -> String {
    let sign = if c < 0 { "-" } else { "" };
    format!("{sign}{}.{:02}", c.abs() / 100, c.abs() % 100)
}

fn format_cents(c: i64) -> String {
    let sign = if c < 0 { "-" } else { "" };
    format!("{sign}${}.{:02}", c.abs() / 100, c.abs() % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cents(c: i64) -> PartSpec {
        PartSpec {
            amount: AmountSpec::Cents(c),
            category: None,
            name: None,
        }
    }

    #[test]
    fn parses_amounts_percentages_and_rest() {
        assert_eq!(parse_part("12.5").unwrap().amount, AmountSpec::Cents(1250));
        assert_eq!(parse_part("$40").unwrap().amount, AmountSpec::Cents(4000));
        assert_eq!(parse_part("25%").unwrap().amount, AmountSpec::Percent(2500));
        assert_eq!(parse_part("REST").unwrap().amount, AmountSpec::Rest);
        let p = parse_part("10:Food & Drink:Lunch: with Sam").unwrap();
        assert_eq!(p.category.as_deref(), Some("Food & Drink"));
        assert_eq!(p.name.as_deref(), Some("Lunch: with Sam"));
    }

    #[test]
    fn rejects_bad_amounts() {
        for bad in ["", "abc", "-5", "0", "1.234", "150%", "0%"] {
            assert!(parse_part(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn exact_parts_must_match_total_and_take_parent_sign() {
        assert_eq!(
            allocate_cents(-10_000, &[cents(6_000), cents(4_000)]).unwrap(),
            vec![-6_000, -4_000]
        );
        assert!(allocate_cents(10_000, &[cents(6_000), cents(3_999)]).is_err());
    }

    #[test]
    fn rest_spreads_leftover_cents() {
        let rest = PartSpec {
            amount: AmountSpec::Rest,
            category: None,
            name: None,
        };
        assert_eq!(
            allocate_cents(1_000, &[rest.clone(), rest.clone(), rest]).unwrap(),
            vec![334, 333, 333]
        );
        assert_eq!(even_specs(3).unwrap().len(), 3);
    }

    #[test]
    fn percentages_round_to_cents() {
        let pct = |bp| PartSpec {
            amount: AmountSpec::Percent(bp),
            category: None,
            name: None,
        };
        assert_eq!(
            allocate_cents(5_748, &[pct(5_000), pct(5_000)]).unwrap(),
            vec![2_874, 2_874]
        );
        assert!(allocate_cents(100, &[pct(1), cents(100)]).is_err());
    }
}
