//! Pool workers own the whole discovery-to-execution path. No unhealthy pool
//! can invalidate an independent pool's plan or gate its first snapshot.
use crate::config::Config;
use crate::executor::{ExecutionReport, execute};
use crate::parallel::map_bounded;
use crate::planner::{Plan, build_plan, resolve_sections};
use crate::zfs::Inventory;
use anyhow::{Context, Result};
use chrono::Utc;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Run {
    pub inventory: Inventory,
    pub inventory_elapsed: Duration,
    pub plan: Plan,
    pub report: ExecutionReport,
}

pub fn by_pool(
    config: &Config,
    execute_actions: bool,
    dry_run: bool,
    verbose: bool,
    filter: impl Fn(&mut Plan) + Sync,
) -> Result<Run> {
    let mut groups = BTreeMap::new();
    for root in config.datasets.keys() {
        groups
            .entry(Inventory::pool_for_dataset(root))
            .or_insert_with(Vec::new)
            .push(root);
    }
    let settings = &config.settings;
    let limit = match settings.max_parallel_pools {
        0 => groups.len(),
        cap => cap,
    };
    let worker = |roots: Vec<&String>| -> Result<Run> {
        let start = Instant::now();
        let inventory = Inventory::discover(settings, roots.iter().map(|name| name.as_str()))?;
        let inventory_elapsed = start.elapsed();
        let resolved = resolve_sections(config, &inventory, roots)?;
        let mut plan = build_plan(config, &inventory, &resolved, Utc::now())?;
        filter(&mut plan);
        for dataset in &inventory.missing {
            let message = format!("configured dataset {dataset:?} does not exist in ZFS, skipped");
            plan.missing_datasets.push(dataset.clone());
            if execute_actions && !dry_run && !config.datasets[dataset].optional {
                plan.errors.push(message);
            } else {
                plan.warnings.push(message);
            }
        }
        let report = if execute_actions {
            execute(&plan, settings, dry_run, verbose)?
        } else {
            ExecutionReport::default()
        };
        Ok(Run {
            inventory,
            inventory_elapsed,
            plan,
            report,
        })
    };
    let results = map_bounded(
        groups.into_iter().collect(),
        limit,
        "zsnap-inventory",
        |(pool, roots)| (pool, worker(roots)),
    )
    .context("failed to start pool workers")?;
    let mut combined = Run::default();
    let Run {
        inventory,
        inventory_elapsed,
        plan,
        report,
    } = &mut combined;
    report.dry_run = dry_run;
    for (pool, result) in results {
        let mut part = match result {
            Ok(part) => part,
            Err(error) => {
                plan.errors.push(format!("[{pool}] {error:#}"));
                continue;
            }
        };
        *inventory_elapsed = (*inventory_elapsed).max(part.inventory_elapsed);
        inventory.datasets.append(&mut part.inventory.datasets);
        inventory.pools.append(&mut part.inventory.pools);
        if inventory.snapshots.is_empty() {
            inventory.snapshots = part.inventory.snapshots;
        } else {
            inventory.snapshots.append(&mut part.inventory.snapshots);
        }
        inventory.missing.append(&mut part.inventory.missing);
        plan.snapshots.append(&mut part.plan.snapshots);
        plan.prunes.append(&mut part.plan.prunes);
        plan.deferred_prune_datasets
            .append(&mut part.plan.deferred_prune_datasets);
        plan.protected_snapshots
            .append(&mut part.plan.protected_snapshots);
        plan.errors.append(&mut part.plan.errors);
        plan.warnings.append(&mut part.plan.warnings);
        plan.missing_datasets
            .append(&mut part.plan.missing_datasets);
        report.snapshots_created += part.report.snapshots_created;
        report.snapshots_pruned += part.report.snapshots_pruned;
        report.logs.append(&mut part.report.logs);
        report.errors.append(&mut part.report.errors);
    }
    report.warnings.clone_from(&plan.warnings);
    report.errors.extend_from_slice(&plan.errors);
    report.missing_datasets.clone_from(&plan.missing_datasets);
    Ok(combined)
}
