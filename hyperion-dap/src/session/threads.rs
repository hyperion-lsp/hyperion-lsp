// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Live JVM thread state & monitor deadlock detection for DAP `threads`.

use std::collections::{HashMap, HashSet};

use hyperion_jdwp::commands::Command;
use hyperion_jdwp::replies::{self, ThreadStatusInfo};

use super::presentation::jni_sig_to_display;
use super::DebugSession;
use crate::types::{Thread, ThreadDeadlock, ThreadsResponseBody};

struct RawThreadSnapshot {
    id: u64,
    name: String,
    status: Option<ThreadStatusInfo>,
    owned_monitors: Vec<u64>,
    contended_monitor: Option<u64>,
}

/// Detect cycles in the JVM monitor wait-for graph:
/// `thread -> contended_monitor -> owner_thread -> ...`.
///
/// Returns deduplicated cycles (each rotated so the lowest `thread_id` is first).
pub(crate) fn detect_monitor_deadlocks(
    owned_by_thread: &HashMap<u64, Vec<u64>>,
    contended_by_thread: &HashMap<u64, u64>,
) -> Vec<Vec<u64>> {
    let mut monitor_owner: HashMap<u64, u64> = HashMap::new();
    for (&tid, monitors) in owned_by_thread {
        for &mon in monitors {
            monitor_owner.insert(mon, tid);
        }
    }

    let mut seen_cycles: HashSet<Vec<u64>> = HashSet::new();
    let mut cycles: Vec<Vec<u64>> = Vec::new();

    let mut thread_ids: Vec<u64> = contended_by_thread.keys().copied().collect();
    thread_ids.sort_unstable();

    for start_tid in thread_ids {
        let mut path: Vec<u64> = Vec::new();
        let mut index_in_path: HashMap<u64, usize> = HashMap::new();
        let mut current = start_tid;

        while let Some(&monitor_id) = contended_by_thread.get(&current) {
            if let Some(&cycle_start) = index_in_path.get(&current) {
                let mut cycle = path[cycle_start..].to_vec();
                if cycle.len() >= 2 {
                    if let Some((min_idx, _)) =
                        cycle.iter().enumerate().min_by_key(|&(_, tid)| *tid)
                    {
                        cycle.rotate_left(min_idx);
                    }
                    if seen_cycles.insert(cycle.clone()) {
                        cycles.push(cycle);
                    }
                }
                break;
            }
            index_in_path.insert(current, path.len());
            path.push(current);

            let Some(&owner_tid) = monitor_owner.get(&monitor_id) else {
                break;
            };
            if owner_tid == current {
                break;
            }
            current = owner_tid;
        }
    }

    cycles
}

impl DebugSession {
    // ---- Handler: threads ----

    pub async fn handle_threads(&mut self) -> Result<ThreadsResponseBody, String> {
        let conn = self.conn()?;
        let id_sizes = *conn.id_sizes();

        let reply = conn
            .send_command(Command::vm_all_threads())
            .await
            .map_err(|e| format!("failed to get threads: {e}"))?;

        let mut data = reply.data;
        let thread_ids =
            replies::parse_all_threads(&mut data, &id_sizes).map_err(|e| e.to_string())?;

        let can_owned = self
            .vm_capabilities
            .is_none_or(|caps| caps.can_get_owned_monitor_info);
        let can_contended = self
            .vm_capabilities
            .is_none_or(|caps| caps.can_get_current_contended_monitor);

        let mut snapshots = Vec::with_capacity(thread_ids.len());
        let mut owned_by_thread: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut contended_by_thread: HashMap<u64, u64> = HashMap::new();
        let mut name_by_id: HashMap<u64, String> = HashMap::with_capacity(thread_ids.len());

        for tid in thread_ids {
            let conn = self.conn()?;
            let name = match conn
                .send_command(Command::thread_name(tid, id_sizes.object_id_size))
                .await
            {
                Ok(r) => {
                    let mut d = r.data;
                    replies::parse_thread_name(&mut d).unwrap_or_else(|_| format!("Thread-{tid}"))
                }
                Err(_) => format!("Thread-{tid}"),
            };

            let status = match conn
                .send_command(Command::thread_status(tid, id_sizes.object_id_size))
                .await
            {
                Ok(r) => {
                    let mut d = r.data;
                    replies::parse_thread_status(&mut d).ok()
                }
                Err(_) => None,
            };

            let is_suspended = status.is_some_and(ThreadStatusInfo::is_suspended);
            let mut owned_monitors = Vec::new();
            let mut contended_monitor = None;

            // JDWP OwnedMonitors / CurrentContendedMonitor require the thread to be suspended.
            if is_suspended {
                if can_owned {
                    if let Ok(r) = conn
                        .send_command(Command::thread_owned_monitors(tid, id_sizes.object_id_size))
                        .await
                    {
                        let mut d = r.data;
                        if let Ok(mons) = replies::parse_owned_monitors(&mut d, &id_sizes) {
                            if !mons.is_empty() {
                                owned_by_thread.insert(tid, mons.clone());
                            }
                            owned_monitors = mons;
                        }
                    }
                }
                if can_contended {
                    if let Ok(r) = conn
                        .send_command(Command::thread_current_contended_monitor(
                            tid,
                            id_sizes.object_id_size,
                        ))
                        .await
                    {
                        let mut d = r.data;
                        if let Ok(Some(mon_id)) =
                            replies::parse_current_contended_monitor(&mut d, &id_sizes)
                        {
                            contended_by_thread.insert(tid, mon_id);
                            contended_monitor = Some(mon_id);
                        }
                    }
                }
            }

            name_by_id.insert(tid, name.clone());
            snapshots.push(RawThreadSnapshot {
                id: tid,
                name,
                status,
                owned_monitors,
                contended_monitor,
            });
        }

        let mut monitor_owner: HashMap<u64, u64> = HashMap::new();
        for (&tid, mons) in &owned_by_thread {
            for &mon in mons {
                monitor_owner.insert(mon, tid);
            }
        }

        let cycles = detect_monitor_deadlocks(&owned_by_thread, &contended_by_thread);
        let deadlocked_ids: HashSet<u64> = cycles.iter().flatten().copied().collect();

        let deadlocks: Vec<ThreadDeadlock> = cycles
            .into_iter()
            .map(|cycle| {
                let thread_names: Vec<String> = cycle
                    .iter()
                    .map(|tid| {
                        name_by_id
                            .get(tid)
                            .cloned()
                            .unwrap_or_else(|| format!("Thread-{tid}"))
                    })
                    .collect();
                let description = format!("Monitor deadlock cycle: {}", thread_names.join(" -> "));
                ThreadDeadlock {
                    thread_ids: cycle,
                    thread_names,
                    description,
                }
            })
            .collect();

        let mut threads = Vec::with_capacity(snapshots.len());
        for snap in snapshots {
            let deadlocked = deadlocked_ids.contains(&snap.id);
            let contended_monitor = match snap.contended_monitor {
                Some(mon_id) => Some(
                    self.describe_monitor(mon_id, &monitor_owner, &name_by_id)
                        .await,
                ),
                None => None,
            };
            let display_name = if deadlocked {
                format!("{} [DEADLOCK]", snap.name)
            } else {
                snap.name
            };
            let owned_count =
                (!snap.owned_monitors.is_empty()).then_some(snap.owned_monitors.len());

            threads.push(Thread {
                id: snap.id,
                name: display_name,
                status: snap.status.map(|s| s.status.as_str().to_owned()),
                suspended: snap.status.map(ThreadStatusInfo::is_suspended),
                contended_monitor,
                owned_monitors_count: owned_count,
                deadlocked: deadlocked.then_some(true),
            });
        }

        Ok(ThreadsResponseBody { threads, deadlocks })
    }

    async fn describe_monitor(
        &mut self,
        monitor_id: u64,
        monitor_owner: &HashMap<u64, u64>,
        name_by_id: &HashMap<u64, String>,
    ) -> String {
        let type_label = match self.runtime_type(monitor_id).await {
            Some(type_id) => self
                .get_class_signature(type_id)
                .await
                .map_or_else(|| "Object".to_owned(), |sig| jni_sig_to_display(&sig)),
            None => "Object".to_owned(),
        };
        match monitor_owner.get(&monitor_id) {
            Some(owner_tid) => {
                let owner_name = name_by_id
                    .get(owner_tid)
                    .cloned()
                    .unwrap_or_else(|| format!("Thread-{owner_tid}"));
                format!("{type_label}@{monitor_id:x} (held by {owner_name})")
            }
            None => format!("{type_label}@{monitor_id:x}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_two_and_three_thread_deadlock_cycles_and_ignores_linear_waits() {
        // 2-thread deadlock: T1 owns M1 waits M2, T2 owns M2 waits M1.
        let mut owned = HashMap::new();
        owned.insert(10, vec![100]);
        owned.insert(20, vec![200]);
        owned.insert(30, vec![300]); // Linear wait chain only.

        let mut contended = HashMap::new();
        contended.insert(10, 200);
        contended.insert(20, 100);
        contended.insert(40, 300); // T40 waits on M300 owned by T30, but T30 isn't blocked.

        let cycles = detect_monitor_deadlocks(&owned, &contended);
        assert_eq!(cycles, vec![vec![10, 20]]);

        // 3-thread deadlock: T1 -> T2 -> T3 -> T1.
        let mut owned3 = HashMap::new();
        owned3.insert(1, vec![11]);
        owned3.insert(2, vec![22]);
        owned3.insert(3, vec![33]);
        let mut contended3 = HashMap::new();
        contended3.insert(1, 22);
        contended3.insert(2, 33);
        contended3.insert(3, 11);

        let cycles3 = detect_monitor_deadlocks(&owned3, &contended3);
        assert_eq!(cycles3, vec![vec![1, 2, 3]]);
    }
}
