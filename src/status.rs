use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::ops::Bound::{Included, Unbounded};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::planner::Plan;
use crate::zfs::Inventory;

pub const STATUS_CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StatusTotals {
    pub pools: usize,
    pub datasets: usize,
    pub snapshots: usize,
    pub managed_snapshots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PoolStatus {
    pub name: String,
    pub capacity_percent: Option<u8>,
    pub datasets: usize,
    pub snapshots: usize,
    pub managed_snapshots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DatasetStatus {
    pub name: String,
    pub pool: String,
    pub snapshots: usize,
    pub managed_snapshots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StatusCache {
    pub version: u32,
    pub generated_at: DateTime<Utc>,
    pub inventory_scan_milliseconds: u64,
    pub scope_roots: Vec<String>,
    pub totals: StatusTotals,
    pub pools: Vec<PoolStatus>,
    pub datasets: Vec<DatasetStatus>,
}

impl StatusCache {
    pub fn from_inventory(
        inventory: &Inventory,
        scope_roots: impl IntoIterator<Item = String>,
        inventory_scan: Duration,
        completed_plan: Option<&Plan>,
    ) -> Self {
        let mut snapshot_counts: BTreeMap<&str, (usize, usize)> = inventory
            .datasets
            .iter()
            .map(|name| (name.as_str(), (0, 0)))
            .collect();
        for snapshot in &inventory.snapshots {
            let counts = snapshot_counts.entry(&snapshot.dataset).or_default();
            counts.0 += 1;
            counts.1 += usize::from(snapshot.managed);
        }

        if let Some(plan) = completed_plan {
            for action in &plan.snapshots {
                let update = |counts: &mut (usize, usize)| {
                    counts.0 += action.names.len();
                    counts.1 += action.names.len();
                };
                update(snapshot_counts.entry(&action.dataset).or_default());
                if action.recursive {
                    let prefix = format!("{}/", action.dataset);
                    for (_, counts) in snapshot_counts
                        .range_mut::<str, _>((Included(prefix.as_str()), Unbounded))
                        .take_while(|(name, _)| name.starts_with(&prefix))
                    {
                        update(counts);
                    }
                }
            }
            for action in &plan.prunes {
                let counts = snapshot_counts.entry(&action.dataset).or_default();
                counts.0 = counts.0.saturating_sub(action.names.len());
                counts.1 = counts.1.saturating_sub(action.names.len());
            }
        }

        let datasets = snapshot_counts
            .into_iter()
            .map(|(name, (snapshots, managed_snapshots))| DatasetStatus {
                pool: Inventory::pool_for_dataset(name).to_owned(),
                name: name.to_owned(),
                snapshots,
                managed_snapshots,
            })
            .collect::<Vec<_>>();

        let mut pools = inventory
            .pools
            .values()
            .map(|pool| {
                (
                    pool.name.clone(),
                    PoolStatus {
                        name: pool.name.clone(),
                        capacity_percent: Some(pool.capacity_percent),
                        datasets: 0,
                        snapshots: 0,
                        managed_snapshots: 0,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        for dataset in &datasets {
            let pool = pools
                .entry(dataset.pool.clone())
                .or_insert_with(|| PoolStatus {
                    name: dataset.pool.clone(),
                    capacity_percent: None,
                    datasets: 0,
                    snapshots: 0,
                    managed_snapshots: 0,
                });
            pool.datasets += 1;
            pool.snapshots += dataset.snapshots;
            pool.managed_snapshots += dataset.managed_snapshots;
        }
        let pools = pools.into_values().collect::<Vec<_>>();
        let snapshots = datasets.iter().map(|dataset| dataset.snapshots).sum();
        let managed_snapshots = datasets
            .iter()
            .map(|dataset| dataset.managed_snapshots)
            .sum();
        let scan_milliseconds = inventory_scan.as_millis().min(u128::from(u64::MAX)) as u64;
        let mut scope_roots = scope_roots.into_iter().collect::<Vec<_>>();
        scope_roots.sort();
        scope_roots.dedup();

        Self {
            version: STATUS_CACHE_VERSION,
            generated_at: Utc::now(),
            inventory_scan_milliseconds: scan_milliseconds,
            scope_roots,
            totals: StatusTotals {
                pools: pools.len(),
                datasets: datasets.len(),
                snapshots,
                managed_snapshots,
            },
            pools,
            datasets,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let contents = fs::read(path)
            .with_context(|| format!("failed to read status cache {}", path.display()))?;
        let cache: Self = serde_json::from_slice(&contents)
            .with_context(|| format!("failed to parse status cache {}", path.display()))?;
        cache
            .validate()
            .with_context(|| format!("invalid status cache {}", path.display()))?;
        Ok(cache)
    }

    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        self.validate()?;
        write_json_atomic(path, self)
    }
}

pub fn state_path(cache: &Path, suffix: &str) -> PathBuf {
    let mut name = cache.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

pub fn write_json_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_existed = parent.exists();
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create status cache directory {}",
            parent.display()
        )
    })?;
    if !parent_existed {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o750)).with_context(|| {
            format!(
                "failed to set status cache directory permissions on {}",
                parent.display()
            )
        })?;
    }

    let file_name = path
        .file_name()
        .context("status cache path must name a file")?
        .to_string_lossy();
    let nonce = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let temporary = parent.join(format!(".{file_name}.tmp.{}.{nonce}", std::process::id()));
    let result = (|| -> Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .with_context(|| {
                format!(
                    "failed to create temporary status cache {}",
                    temporary.display()
                )
            })?;
        let mut writer = BufWriter::new(&file);
        serde_json::to_writer_pretty(&mut writer, value).with_context(|| {
            format!(
                "failed to serialize temporary status cache {}",
                temporary.display()
            )
        })?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        file.sync_all().with_context(|| {
            format!(
                "failed to synchronize temporary status cache {}",
                temporary.display()
            )
        })?;
        fs::rename(&temporary, path).with_context(|| {
            format!(
                "failed to atomically replace status cache {}",
                path.display()
            )
        })?;
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .with_context(|| {
                format!(
                    "failed to synchronize status cache directory {}",
                    parent.display()
                )
            })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

impl StatusCache {
    /// Rejects caches written in another format version. The file is only ever written
    /// by zsnap itself, and `deny_unknown_fields` already catches structural damage.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == STATUS_CACHE_VERSION,
            "unsupported status cache version {}; expected {}",
            self.version,
            STATUS_CACHE_VERSION
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Policy;
    use crate::planner::{PruneAction, SnapshotAction};
    use crate::zfs::{Pool, Snapshot};
    use tempfile::tempdir;

    #[test]
    fn summarizes_inventory_and_applies_a_completed_plan() {
        let inventory = Inventory {
            datasets: ["tank", "tank/a", "tank/b", "backup"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            snapshots: vec![
                snapshot("tank", "manual", false),
                snapshot("tank/a", "old", true),
                snapshot("tank/a", "manual", false),
                snapshot("backup", "keep", true),
            ],
            pools: [pool("tank", 75), pool("backup", 40)]
                .into_iter()
                .map(|pool| (pool.name.clone(), pool))
                .collect(),
            missing: Default::default(),
        };
        let policy = Policy::default();
        let plan = Plan {
            snapshots: vec![SnapshotAction {
                pool: "tank".to_owned(),
                dataset: "tank".to_owned(),
                recursive: true,
                descendants: 2,
                names: vec!["new".to_owned()],
                kinds: vec![],
                policy: policy.clone(),
            }],
            prunes: vec![PruneAction {
                guids: Default::default(),
                zero_retention: vec![],
                pool: "tank".to_owned(),
                dataset: "tank/a".to_owned(),
                names: vec!["old".to_owned()],
                policy,
            }],
            ..Plan::default()
        };

        let cache = StatusCache::from_inventory(
            &inventory,
            ["tank".to_owned(), "backup".to_owned()],
            Duration::from_millis(123),
            Some(&plan),
        );

        assert_eq!(cache.inventory_scan_milliseconds, 123);
        assert_eq!(cache.totals.pools, 2);
        assert_eq!(cache.totals.datasets, 4);
        assert_eq!(cache.totals.snapshots, 6);
        assert_eq!(cache.totals.managed_snapshots, 4);
        let tank = cache.pools.iter().find(|pool| pool.name == "tank").unwrap();
        assert_eq!(tank.datasets, 3);
        assert_eq!(tank.snapshots, 5);
        assert_eq!(tank.managed_snapshots, 3);
        cache.validate().unwrap();
    }

    #[test]
    fn atomically_round_trips_with_restricted_permissions() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("zsnap.cache");
        let cache =
            StatusCache::from_inventory(&Inventory::default(), Vec::new(), Duration::ZERO, None);

        cache.write_atomic(&path).unwrap();

        assert_eq!(StatusCache::load(&path).unwrap(), cache);
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn snapshot(dataset: &str, name: &str, managed: bool) -> Snapshot {
        Snapshot {
            guid: 1,
            nonstandard_marker: false,
            dataset: dataset.to_owned(),
            name: name.to_owned(),
            created: 0,
            managed,
            user_holds: 0,
            has_clones: false,
        }
    }

    fn pool(name: &str, capacity_percent: u8) -> Pool {
        Pool {
            name: name.to_owned(),
            capacity_percent,
        }
    }
}
