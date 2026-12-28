// Copyright 2021-2023 Kata Contributors
//
// SPDX-License-Identifier: Apache-2.0
//

use serde::{Deserialize, Serialize};
use std::vec;

use super::common::{
    CgroupHierarchy, Properties, NO_SUCH_UNIT_ERROR, SIGNAL_KILL, SLICE_SUFFIX, UNIT_MODE_REPLACE,
    WHO_ENUM_ALL,
};
use super::interface::system::ManagerProxy as SystemManager;
use anyhow::{anyhow, Context, Result};
use zbus::Variant as Value;

pub trait SystemdInterface {
    fn start_unit(&self, pid: i32, parent: &str, cg_hierarchy: &CgroupHierarchy) -> Result<()>;
    fn set_properties(&self, properties: &Properties) -> Result<()>;
    fn kill_unit(&self) -> Result<()>;
    fn freeze_unit(&self) -> Result<()>;
    fn thaw_unit(&self) -> Result<()>;
    fn add_process(&self, pid: i32, subcgroup: &str) -> Result<()>;
    fn get_version(&self) -> Result<String>;
    fn unit_exists(&self) -> Result<bool>;
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DBusClient {
    unit_name: String,
}

impl DBusClient {
    pub fn new(unit_name: String) -> Self {
        Self { unit_name }
    }

    /// Runs `call` against systemd's manager on a new system bus connection.
    ///
    /// zbus 6 has no blocking API, so the connection is opened, used and
    /// dropped inside one `zbus::block_on`, which drives it on this thread.
    fn with_manager<T>(
        &self,
        call: impl AsyncFnOnce(SystemManager<'static>) -> Result<T>,
    ) -> Result<T> {
        zbus::block_on(async {
            let connection = zbus::Connection::system()
                .await
                .context("Establishing a D-Bus connection")?;
            let proxy = SystemManager::new(&connection)
                .await
                .context("Building a D-Bus proxy manager")?;

            call(proxy).await
        })
    }
}

impl SystemdInterface for DBusClient {
    fn start_unit(&self, pid: i32, parent: &str, cg_hierarchy: &CgroupHierarchy) -> Result<()> {
        // enable CPUAccounting & MemoryAccounting & (Block)IOAccounting by default
        let mut properties: Properties = vec![
            ("CPUAccounting", Value::Bool(true)),
            ("DefaultDependencies", Value::Bool(false)),
            ("MemoryAccounting", Value::Bool(true)),
            ("TasksAccounting", Value::Bool(true)),
            ("Description", Value::Str("kata-agent container".into())),
            ("PIDs", Value::Array(vec![pid as u32].into())),
        ];

        match *cg_hierarchy {
            CgroupHierarchy::Legacy => properties.push(("IOAccounting", Value::Bool(true))),
            CgroupHierarchy::Unified => properties.push(("BlockIOAccounting", Value::Bool(true))),
        }

        if self.unit_name.ends_with(SLICE_SUFFIX) {
            properties.push(("Wants", Value::Str(parent.into())));
        } else {
            properties.push(("Slice", Value::Str(parent.into())));
            properties.push(("Delegate", Value::Bool(true)));
        }

        self.with_manager(async |proxy| {
            proxy
                .start_transient_unit(&self.unit_name, UNIT_MODE_REPLACE, &properties, &[])
                .await
                .context(format!("failed to start transient unit {}", self.unit_name))?;

            Ok(())
        })
    }

    fn set_properties(&self, properties: &Properties) -> Result<()> {
        self.with_manager(async |proxy| {
            proxy
                .set_unit_properties(&self.unit_name, true, properties)
                .await
                .context(format!("failed to set unit {} properties", self.unit_name))?;

            Ok(())
        })
    }

    fn kill_unit(&self) -> Result<()> {
        self.with_manager(async |proxy| {
            proxy
                .kill_unit(&self.unit_name, WHO_ENUM_ALL, SIGNAL_KILL)
                .await
                .or_else(|e| match e {
                    zbus::Error::MethodError(error_name, _, _)
                        if error_name.as_str() == NO_SUCH_UNIT_ERROR =>
                    {
                        Ok(())
                    }
                    _ => Err(e),
                })
                .context(format!("failed to kill unit {}", self.unit_name))?;

            Ok(())
        })
    }

    fn freeze_unit(&self) -> Result<()> {
        self.with_manager(async |proxy| {
            proxy
                .freeze_unit(&self.unit_name)
                .await
                .context(format!("failed to freeze unit {}", self.unit_name))?;

            Ok(())
        })
    }

    fn thaw_unit(&self) -> Result<()> {
        self.with_manager(async |proxy| {
            proxy
                .thaw_unit(&self.unit_name)
                .await
                .context(format!("failed to thaw unit {}", self.unit_name))?;

            Ok(())
        })
    }

    fn get_version(&self) -> Result<String> {
        self.with_manager(async |proxy| {
            proxy
                .version()
                .await
                .context("failed to get systemd version")
        })
    }

    fn unit_exists(&self) -> Result<bool> {
        self.with_manager(async |proxy| match proxy.get_unit(&self.unit_name).await {
            Ok(_) => Ok(true),
            Err(zbus::Error::MethodError(error_name, _, _))
                if error_name.as_str() == NO_SUCH_UNIT_ERROR =>
            {
                Ok(false)
            }
            Err(e) => Err(anyhow!(format!(
                "failed to check if unit {} exists: {:?}",
                self.unit_name, e
            ))),
        })
    }

    fn add_process(&self, pid: i32, subcgroup: &str) -> Result<()> {
        self.with_manager(async |proxy| {
            proxy
                .attach_processes_to_unit(&self.unit_name, subcgroup, &[pid as u32])
                .await
                .context(format!(
                    "failed to add process into unit {}",
                    self.unit_name
                ))?;

            Ok(())
        })
    }
}
