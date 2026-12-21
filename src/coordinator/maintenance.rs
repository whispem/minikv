//! Verify, repair and compact: the maintenance of the volumes, run by the
//! leader on request (`POST /admin/verify`, `/admin/repair`,
//! `/admin/compact`).
//!
//! Verify reads every blob of every live volume (its size and BLAKE3) and
//! checks each copy that the metadata lists. Repair writes a healthy copy
//! where one is missing or corrupted, and when fewer copies than
//! `--replicas` live on live volumes, it adds copies on other live volumes
//! and records them through Raft, as long as the key still has the same
//! blob. A blob that no key refers to is reported, never removed: it may
//! belong to a write in progress.

use crate::common::blake3_hash;
use crate::common::sync::lock;
use crate::coordinator::metadata::{KeyMetadata, VolumeMetadata};
use crate::coordinator::objects::{ObjectError, ObjectStore, blob_key, consensus_error, now_ms};
use crate::coordinator::state::Command;
use crate::coordinator::volume_client::ClientError;
use crate::proto::InventoryItem;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// Problems listed in a report; the counts cover them all.
const LISTED: usize = 100;

#[derive(Debug, Clone, Serialize)]
pub struct Problem {
    pub key: String,
    pub volume: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeCheck {
    pub volume_id: String,
    pub blobs: u64,
    pub disk_bytes: u64,
    /// Damage found in its segments when the volume started.
    pub damage: Vec<String>,
    /// Why the volume could not be read, if it could not.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct VerifyReport {
    pub keys: u64,
    /// Keys with at least `--replicas` healthy copies.
    pub healthy: u64,
    /// Keys with a healthy copy, but fewer than `--replicas`.
    pub under_replicated: u64,
    /// Keys without a healthy copy, some of whose volumes are not live.
    pub unavailable: u64,
    /// Keys without a healthy copy on any of their volumes, all live.
    pub lost: u64,
    pub missing_copies: u64,
    pub corrupted_copies: u64,
    pub copies_on_volumes_not_live: u64,
    /// Blobs that no key refers to.
    pub orphans: u64,
    pub orphan_bytes: u64,
    pub problems: Vec<Problem>,
    pub volumes: Vec<VolumeCheck>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RepairReport {
    /// The state before the repair.
    pub before: VerifyReport,
    pub copies_written: u64,
    /// Keys whose list of volumes changed.
    pub keys_moved: u64,
    /// Keys written or deleted during the repair, left as they are.
    pub keys_changed_meanwhile: u64,
    pub failures: Vec<Problem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VolumeCompaction {
    pub volume_id: String,
    pub segments_rewritten: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Blobs whose record could not be read, dropped from the volume; a
    /// repair copies them back.
    pub dropped: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CompactReport {
    pub volumes: Vec<VolumeCompaction>,
}

#[derive(Debug, Clone, PartialEq)]
enum Copy {
    Healthy,
    Missing,
    Corrupted(String),
    NotLive,
}

/// The copies of one key.
struct KeyCheck {
    meta: KeyMetadata,
    copies: Vec<(String, Copy)>,
}

impl KeyCheck {
    fn healthy(&self) -> Vec<String> {
        self.copies
            .iter()
            .filter(|(_, copy)| *copy == Copy::Healthy)
            .map(|(volume, _)| volume.clone())
            .collect()
    }
}

fn metadata_error(e: crate::Error) -> ObjectError {
    ObjectError::Metadata(e.to_string())
}

fn push_problem(problems: &mut Vec<Problem>, key: &str, volume: &str, detail: String) {
    if problems.len() < LISTED {
        problems.push(Problem {
            key: key.to_string(),
            volume: volume.to_string(),
            detail,
        });
    }
}

impl ObjectStore {
    /// Reads every live volume and checks every copy of every key.
    async fn survey(
        &self,
    ) -> Result<(VerifyReport, Vec<KeyCheck>, Vec<VolumeMetadata>), ObjectError> {
        self.ensure_leader().await?;
        self.raft.read_barrier().await.map_err(consensus_error)?;
        let metas = self.metadata.list_key_metadata().map_err(metadata_error)?;
        let live = self.live_volumes();
        let wanted = lock(&self.placement).replicas();

        let mut report = VerifyReport::default();
        let mut inventories: HashMap<String, HashMap<String, InventoryItem>> = HashMap::new();
        for volume in &live {
            let read = async {
                let mut client = self.client(&volume.grpc_address)?;
                let ping = client.ping().await?;
                let items = client.inventory().await?;
                Ok::<_, ClientError>((ping, items))
            };
            match read.await {
                Ok((ping, items)) => {
                    report.volumes.push(VolumeCheck {
                        volume_id: volume.volume_id.clone(),
                        blobs: items.len() as u64,
                        disk_bytes: ping.disk_bytes,
                        damage: ping.damage,
                        error: None,
                    });
                    inventories.insert(
                        volume.volume_id.clone(),
                        items
                            .into_iter()
                            .map(|item| (item.key.clone(), item))
                            .collect(),
                    );
                }
                Err(e) => report.volumes.push(VolumeCheck {
                    volume_id: volume.volume_id.clone(),
                    blobs: 0,
                    disk_bytes: 0,
                    damage: Vec::new(),
                    error: Some(e.to_string()),
                }),
            }
        }

        let mut referenced: HashSet<(String, String)> = HashSet::new();
        let mut checks = Vec::new();
        for meta in metas {
            let blob = blob_key(&meta).to_string();
            let mut copies = Vec::new();
            for volume in &meta.replicas {
                referenced.insert((volume.clone(), blob.clone()));
                let copy = match inventories.get(volume) {
                    None => Copy::NotLive,
                    Some(inventory) => match inventory.get(&blob) {
                        None => Copy::Missing,
                        Some(item) if !item.error.is_empty() => Copy::Corrupted(item.error.clone()),
                        Some(item) if item.size != meta.size || item.blake3 != meta.blake3 => {
                            Copy::Corrupted(format!(
                                "{} bytes with BLAKE3 {}, expected {} bytes with BLAKE3 {}",
                                item.size, item.blake3, meta.size, meta.blake3
                            ))
                        }
                        Some(_) => Copy::Healthy,
                    },
                };
                match &copy {
                    Copy::Healthy => {}
                    Copy::Missing => {
                        report.missing_copies += 1;
                        push_problem(&mut report.problems, &meta.key, volume, "missing".into());
                    }
                    Copy::Corrupted(detail) => {
                        report.corrupted_copies += 1;
                        push_problem(
                            &mut report.problems,
                            &meta.key,
                            volume,
                            format!("corrupted: {}", detail),
                        );
                    }
                    Copy::NotLive => {
                        report.copies_on_volumes_not_live += 1;
                        push_problem(
                            &mut report.problems,
                            &meta.key,
                            volume,
                            "the volume is not live".into(),
                        );
                    }
                }
                copies.push((volume.clone(), copy));
            }
            let check = KeyCheck { meta, copies };
            let healthy = check.healthy().len();
            report.keys += 1;
            if healthy >= wanted {
                report.healthy += 1;
            } else if healthy > 0 {
                report.under_replicated += 1;
            } else if check.copies.iter().any(|(_, copy)| *copy == Copy::NotLive) {
                report.unavailable += 1;
            } else {
                report.lost += 1;
            }
            checks.push(check);
        }

        for (volume, inventory) in &inventories {
            for item in inventory.values() {
                if !referenced.contains(&(volume.clone(), item.key.clone())) {
                    report.orphans += 1;
                    report.orphan_bytes += item.size;
                }
            }
        }
        Ok((report, checks, live))
    }

    pub async fn verify(&self) -> Result<VerifyReport, ObjectError> {
        Ok(self.survey().await?.0)
    }

    /// Writes `data` as blob `blob` on `volume`.
    async fn write_copy(
        &self,
        volume: &VolumeMetadata,
        blob: &str,
        data: &[u8],
        checksum: &str,
    ) -> Result<(), ClientError> {
        let mut client = self.client(&volume.grpc_address)?;
        let upload_id = format!("{:032x}", rand::random::<u128>());
        let prepared = client
            .prepare(
                blob.to_string(),
                upload_id.clone(),
                data.to_vec(),
                checksum.to_string(),
            )
            .await?;
        if !prepared.ok {
            return Err(prepared.error.into());
        }
        let committed = client.commit(upload_id, blob.to_string()).await?;
        if !committed.ok {
            return Err(committed.error.into());
        }
        Ok(())
    }

    /// A healthy copy of the blob of `check`, read from one of its volumes.
    async fn read_healthy(&self, check: &KeyCheck, live: &[VolumeMetadata]) -> Option<Vec<u8>> {
        for volume_id in check.healthy() {
            let Some(volume) = live.iter().find(|v| v.volume_id == volume_id) else {
                continue;
            };
            let Ok(mut client) = self.client(&volume.grpc_address) else {
                continue;
            };
            if let Ok(Some(data)) = client.pull(blob_key(&check.meta).to_string()).await
                && blake3_hash(&data) == check.meta.blake3
            {
                return Some(data);
            }
        }
        None
    }

    pub async fn repair(&self) -> Result<RepairReport, ObjectError> {
        let (before, checks, live) = self.survey().await?;
        let wanted = lock(&self.placement).replicas();
        let mut report = RepairReport::default();

        for check in checks {
            let healthy = check.healthy();
            let broken_live: Vec<String> = check
                .copies
                .iter()
                .filter(|(_, copy)| matches!(copy, Copy::Missing | Copy::Corrupted(_)))
                .map(|(volume, _)| volume.clone())
                .collect();
            if healthy.is_empty() || (broken_live.is_empty() && healthy.len() >= wanted) {
                continue;
            }
            let key = check.meta.key.clone();
            match self.metadata.get_key(&key) {
                Ok(Some(current)) if current.blob_id == check.meta.blob_id => {}
                _ => {
                    report.keys_changed_meanwhile += 1;
                    continue;
                }
            }
            let Some(data) = self.read_healthy(&check, &live).await else {
                push_problem(
                    &mut report.failures,
                    &key,
                    "",
                    "no copy could be read".into(),
                );
                continue;
            };
            let blob = blob_key(&check.meta).to_string();

            let mut placed: Vec<String> = healthy.clone();
            for volume_id in &broken_live {
                let Some(volume) = live.iter().find(|v| &v.volume_id == volume_id) else {
                    continue;
                };
                match self
                    .write_copy(volume, &blob, &data, &check.meta.blake3)
                    .await
                {
                    Ok(()) => {
                        report.copies_written += 1;
                        placed.push(volume_id.clone());
                    }
                    Err(e) => push_problem(&mut report.failures, &key, volume_id, e.to_string()),
                }
            }

            // Too few copies on live volumes: add some on live volumes that
            // do not hold the key.
            let mut added = Vec::new();
            if placed.len() < wanted {
                let others: Vec<VolumeMetadata> = live
                    .iter()
                    .filter(|v| !check.meta.replicas.contains(&v.volume_id))
                    .cloned()
                    .collect();
                let ranked = lock(&self.placement).select_available(&key, &others);
                for volume_id in ranked.into_iter().take(wanted - placed.len()) {
                    let Some(volume) = others.iter().find(|v| v.volume_id == volume_id) else {
                        continue;
                    };
                    match self
                        .write_copy(volume, &blob, &data, &check.meta.blake3)
                        .await
                    {
                        Ok(()) => {
                            report.copies_written += 1;
                            added.push(volume_id);
                        }
                        Err(e) => {
                            push_problem(&mut report.failures, &key, &volume_id, e.to_string())
                        }
                    }
                }
            }
            if added.is_empty() {
                continue;
            }

            // The new list: the copies on live volumes, then the volumes not
            // live, as long as the list is short of `--replicas`.
            let mut replicas = placed.clone();
            replicas.extend(added.iter().cloned());
            for (volume, copy) in &check.copies {
                if *copy == Copy::NotLive && replicas.len() < wanted {
                    replicas.push(volume.clone());
                }
            }
            let command = Command::SetReplicas {
                key: key.clone(),
                blob_id: check.meta.blob_id.clone(),
                replicas: replicas.clone(),
                updated_at: now_ms(),
            }
            .encode()
            .map_err(metadata_error)?;
            let proposed = self.raft.propose(command).await.map_err(consensus_error);
            let recorded = matches!(
                self.metadata.get_key(&key),
                Ok(Some(meta)) if meta.blob_id == check.meta.blob_id && meta.replicas == replicas
            );
            if proposed.is_ok() && recorded {
                report.keys_moved += 1;
                // The volumes dropped from the list hold a copy no key
                // refers to anymore, once they come back.
            } else {
                // The key changed meanwhile, or the change may not be
                // recorded: the new copies would be orphans.
                self.delete_blob_from(&added, &blob).await;
                match proposed {
                    Err(e) => push_problem(&mut report.failures, &key, "", e.to_string()),
                    Ok(_) => report.keys_changed_meanwhile += 1,
                }
            }
        }
        report.before = before;
        Ok(report)
    }

    /// Compacts every live volume, one segment at a time.
    pub async fn compact(&self) -> Result<CompactReport, ObjectError> {
        self.ensure_leader().await?;
        let mut report = CompactReport::default();
        for volume in self.live_volumes() {
            let mut result = VolumeCompaction {
                volume_id: volume.volume_id.clone(),
                segments_rewritten: 0,
                bytes_before: 0,
                bytes_after: 0,
                dropped: Vec::new(),
                error: None,
            };
            let run = async {
                let mut client = self.client(&volume.grpc_address)?;
                for segment in client.seal().await? {
                    let done = client.compact_segment(segment).await?;
                    result.segments_rewritten += 1;
                    result.bytes_before += done.bytes_before;
                    result.bytes_after += done.bytes_after;
                    result.dropped.extend(done.dropped);
                }
                Ok::<_, ClientError>(())
            };
            if let Err(e) = run.await {
                result.error = Some(e.to_string());
            }
            report.volumes.push(result);
        }
        Ok(report)
    }
}
