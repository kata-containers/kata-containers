// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0
//

use std::os::unix::io::AsRawFd;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use kata_types::mount::StorageDevice;
use protocols::agent::Storage;
use tokio_vsock::VsockStream;

use super::{common_storage_handler, StorageContext, StorageDeviceGeneric, StorageHandler};

fn parse_storage(storage: &Storage) -> Result<(u32, bool)> {
    if storage.fstype != "9p"
        || !Path::new(&storage.source).is_absolute()
        || storage.source.contains([',', '\0', '\n', '\r'])
        || Path::new(&storage.source).components().any(|c| c == Component::ParentDir)
    {
        return Err(anyhow!("invalid 9p-vsock export"));
    }
    if storage.driver_options.len() != 1 {
        return Err(anyhow!("9p-vsock requires one port"));
    }
    let port: u32 = storage.driver_options[0]
        .strip_prefix("port=")
        .ok_or_else(|| anyhow!("missing 9p-vsock port"))?
        .parse().context("invalid 9p-vsock port")?;
    if !(1025..u32::MAX).contains(&port) {
        return Err(anyhow!("reserved 9p-vsock port"));
    }
    if storage.options.len() != 1 || !matches!(storage.options[0].as_str(), "ro" | "rw") {
        return Err(anyhow!("9p-vsock options must be ro or rw"));
    }
    Ok((port, storage.options[0] == "ro"))
}

pub struct VsockFsHandler;

struct VsockFsDevice {
    mount: StorageDeviceGeneric,
    connection: Mutex<Option<VsockStream>>,
}

impl StorageDevice for VsockFsDevice {
    fn path(&self) -> Option<&str> {
        self.mount.path()
    }

    fn cleanup(&self) -> Result<()> {
        self.mount.cleanup()?;
        self.connection.lock().map_err(|_| anyhow!("9p-vsock connection lock poisoned"))?.take();
        Ok(())
    }
}

#[async_trait::async_trait]
impl StorageHandler for VsockFsHandler {
    fn driver_types(&self) -> &[&str] {
        &["9p-vsock"]
    }

    async fn create_device(&self, mut storage: Storage, ctx: &mut StorageContext) -> Result<Arc<dyn StorageDevice>> {
        let (port, _) = parse_storage(&storage)?;
        let connection = tokio::time::timeout(Duration::from_secs(10), VsockStream::connect(2, port))
            .await.context("9p-vsock connect timed out")?.context("9p-vsock connect failed")?;
        let fd = connection.as_raw_fd();
        storage.options.extend([
            "trans=fd".into(), format!("rfdno={fd}"), format!("wfdno={fd}"),
            "version=9p2000.L".into(), "uname=root".into(), "access=0".into(),
            "cache=none".into(), "msize=65536".into(), format!("aname={}", storage.source),
        ]);
        let mount = StorageDeviceGeneric::new(storage.mount_point.clone());
        if let Err(error) = common_storage_handler(ctx.logger, &storage) {
            if let Err(cleanup_error) = mount.cleanup() {
                return Err(error.context(format!("9p-vsock cleanup failed: {cleanup_error}")));
            }
            return Err(error);
        }
        Ok(Arc::new(VsockFsDevice { mount, connection: Mutex::new(Some(connection)) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocols::agent::Storage;

    fn storage() -> Storage {
        Storage {
            driver: "9p-vsock".into(),
            source: "/data/export".into(),
            fstype: "9p".into(),
            mount_point: "/run/kata-containers/shared/containers/test".into(),
            driver_options: vec!["port=10001".into()],
            options: vec!["rw".into()],
            ..Default::default()
        }
    }

    #[test]
    fn accepts_export_and_preserves_readonly() {
        let mut input = storage();
        assert_eq!(parse_storage(&input).unwrap(), (10001, false));
        input.options = vec!["ro".into()];
        assert_eq!(parse_storage(&input).unwrap(), (10001, true));
    }

    #[test]
    fn rejects_missing_duplicate_or_reserved_port() {
        for options in [vec![], vec!["port=0"], vec!["port=1024"],
                        vec!["port=4294967295"], vec!["port=no"],
                        vec!["port=10001", "port=10002"], vec!["cid=3"]] {
            let mut input = storage();
            input.driver_options = options.into_iter().map(String::from).collect();
            assert!(parse_storage(&input).is_err(), "{:?}", input.driver_options);
        }
    }

    #[test]
    fn rejects_fd_injection_and_conflicting_options() {
        for options in [vec!["rfdno=3"], vec!["trans=tcp"], vec!["aname=/other"],
                        vec!["ro", "rw"], vec!["cache=loose"]] {
            let mut input = storage();
            input.options = options.into_iter().map(String::from).collect();
            assert!(parse_storage(&input).is_err(), "{:?}", input.options);
        }
    }

    #[test]
    fn rejects_invalid_export_or_filesystem() {
        for source in ["", "relative", "/data/../other", "/data,aname=/", "/data\0"] {
            let mut input = storage();
            input.source = source.into();
            assert!(parse_storage(&input).is_err(), "{:?}", source);
        }
        let mut input = storage();
        input.fstype = "virtiofs".into();
        assert!(parse_storage(&input).is_err());
    }
}
