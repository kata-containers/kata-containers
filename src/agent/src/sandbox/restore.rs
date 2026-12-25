// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Context, Result};
use kata_sys_util::validate;
use protocols::agent::ContainerIDMapping;

use super::Sandbox;
use crate::network::{dns_content, refresh_sandbox_file, setup_guest_hostname, update_guest_dns};

impl Sandbox {
    /// Configuration changes are not atomic. On failure the caller must
    /// discard this restored guest rather than retry or resume it.
    pub async fn rebind_sandbox(
        &mut self,
        sandbox_id: &str,
        mappings: &[ContainerIDMapping],
        hostname: &str,
        dns: Vec<String>,
    ) -> Result<()> {
        validate::verify_id(sandbox_id).context("invalid restored sandbox id")?;
        if mappings.len() != self.containers.len() {
            return Err(anyhow!(
                "restore mapping has {} tasks, restored guest has {}",
                mappings.len(),
                self.containers.len()
            ));
        }

        let mut old_ids = HashSet::new();
        let mut new_ids = HashSet::new();
        for mapping in mappings {
            let old_id = &mapping.old_id;
            let new_id = &mapping.new_id;
            validate::verify_id(old_id).context("invalid checkpoint task id")?;
            validate::verify_id(new_id).context("invalid restored task id")?;
            if !old_ids.insert(old_id.as_str()) || !self.containers.contains_key(old_id) {
                return Err(anyhow!(
                    "checkpoint task {old_id} is duplicate or absent in restored guest"
                ));
            }

            if !new_ids.insert(new_id.as_str()) {
                return Err(anyhow!("duplicate restored task id {new_id}"));
            }

            if self
                .creating
                .get(new_id)
                .is_some_and(|token| token.strong_count() != 0)
            {
                return Err(anyhow!("container {new_id} is being created"));
            }

            if old_id != new_id && self.containers.contains_key(new_id) {
                return Err(anyhow!("restored task id {new_id} already exists"));
            }
        }

        // Validate and reassert the Guest freezer state before changing IDs,
        // files, output-reader generations, or container-indexed maps.
        for mapping in mappings {
            self.containers
                .get(&mapping.old_id)
                .ok_or_else(|| anyhow!("checkpoint task {} disappeared", mapping.old_id))?
                .ensure_restored_frozen()
                .with_context(|| {
                    format!("enforce frozen state for restored task {}", mapping.old_id)
                })?;
        }

        self.refresh_restored_config(hostname, dns)?;

        // Acquire the watcher lock before moving any IDs. No await after this.
        self.bind_watcher.rebind_containers(mappings).await?;

        // A whole-VM restore also restores agent RPC tasks that were blocked while reading this process's output.
        // Advancing this generation makes those stale readers stop before the restored process is resumed.
        // The new shim subscribes to the new generation when it reconnects output.
        for container in self.containers.values() {
            for process in container.processes.values() {
                process.invalidate_output_readers();
            }
        }

        for mapping in mappings {
            let old_id = &mapping.old_id;
            let new_id = &mapping.new_id;
            let mut container = self
                .containers
                .remove(old_id)
                .ok_or_else(|| anyhow!("checkpoint task {old_id} disappeared"))?;

            container.id = new_id.clone();
            self.containers.insert(new_id.clone(), container);
            move_map_entry(&mut self.container_mounts, old_id, new_id);
            move_map_entry(&mut self.container_verity_devices, old_id, new_id);
            move_map_entry(&mut self.pcimap, old_id, new_id);

            self.rebind_oom_id(old_id, new_id)?;
        }

        self.id = sandbox_id.to_string();
        info!(self.logger, "restored sandbox IDs rebound"; "container_count" => mappings.len());

        Ok(())
    }

    fn rebind_oom_id(&mut self, old_id: &str, new_id: &str) -> Result<()> {
        if let Some(id) = self.oom_ids.remove(old_id) {
            *id.write()
                .map_err(|_| anyhow!("OOM identity lock poisoned"))? = new_id.to_owned();
            self.oom_ids.insert(new_id.to_owned(), id);
        }
        Ok(())
    }

    fn refresh_private_files(&self, name: &str, old: &str, new: &str) -> Result<()> {
        for ctr in self.containers.values() {
            if let Some(spec) = ctr.config.spec.as_ref() {
                // The bundle stays at its original path across chained restores.
                refresh_sandbox_file(spec, std::path::Path::new(&ctr.root), name, old, new)?;
            }
        }

        Ok(())
    }

    fn refresh_restored_config(&mut self, hostname: &str, dns: Vec<String>) -> Result<()> {
        // Empty fields leave the restored guest configuration unchanged.
        if !hostname.is_empty() && hostname != self.hostname {
            self.shared_utsns
                .set_hostname(hostname)
                .context("set restored sandbox hostname")?;

            self.refresh_private_files(
                "hostname",
                &format!("{}\n", self.hostname),
                &format!("{hostname}\n"),
            )?;

            setup_guest_hostname(hostname)?;

            self.hostname = hostname.to_string();
        }

        if !dns.is_empty() && dns != self.network.dns() {
            let content = dns_content(&dns);

            self.refresh_private_files("resolv.conf", &dns_content(self.network.dns()), &content)?;

            update_guest_dns(&content).context("update restored sandbox DNS")?;

            self.network.reset_dns(dns);
        }

        Ok(())
    }
}

fn move_map_entry<T>(map: &mut HashMap<String, T>, old_id: &str, new_id: &str) {
    if let Some(value) = map.remove(old_id) {
        map.insert(new_id.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn rebind_updates_identity_only_after_config_succeeds() {
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let mut sandbox = super::Sandbox::new(&logger).unwrap();
        sandbox.id = "source".into();
        sandbox.hostname = "original".into();

        // This sandbox has no UTS namespace to enter.
        let err = sandbox
            .rebind_sandbox("target", &[], "new-host", vec![])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("set restored sandbox hostname"));
        assert_eq!(sandbox.id, "source");

        assert_eq!(sandbox.hostname, "original");
    }

    #[tokio::test]
    async fn rebind_preserves_unspecified_hostname() {
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let mut sandbox = super::Sandbox::new(&logger).unwrap();
        sandbox.hostname = "original".into();
        sandbox
            .rebind_sandbox("target", &[], "", vec![])
            .await
            .unwrap();
        assert_eq!(sandbox.id, "target");
        assert_eq!(sandbox.hostname, "original");
    }

    #[tokio::test]
    async fn queued_oom_follows_the_instance_when_an_id_is_reused() {
        use tokio::sync::mpsc::channel;
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let mut sandbox = super::Sandbox::new(&logger).unwrap();
        let (tx, rx) = channel(1);
        sandbox.run_oom_event_monitor(rx, "source".into()).await;
        tx.send("source".into()).await.unwrap();
        // Leave the first event queued until after both restores.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while sandbox.event_rx.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        sandbox.rebind_oom_id("source", "one").unwrap();
        sandbox.rebind_oom_id("one", "two").unwrap();

        let (tx, rx) = channel(1);
        sandbox.run_oom_event_monitor(rx, "source".into()).await;
        tx.send("source".into()).await.unwrap();
        let mut events = sandbox.event_rx.lock().await;
        let first = events.recv().await.unwrap();
        let second = events.recv().await.unwrap();
        assert_eq!(*first.read().unwrap(), "two");
        assert_eq!(*second.read().unwrap(), "source");
    }
}
