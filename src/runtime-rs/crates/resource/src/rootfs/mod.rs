// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

mod nydus_rootfs;
mod share_fs_rootfs;
use agent::Storage;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use kata_types::mount::Mount;
mod block_rootfs;
mod erofs_rootfs;
pub mod virtual_volume;

use hypervisor::{device::device_manager::DeviceManager, Hypervisor};
use virtual_volume::{is_block_virtual_volume, is_kata_virtual_volume, VirtualVolume};

use std::{collections::HashMap, sync::Arc, vec::Vec};
use tokio::sync::RwLock;

use self::{
    block_rootfs::is_block_rootfs, erofs_rootfs::ErofsMultiLayerRootfs,
    nydus_rootfs::NYDUS_ROOTFS_TYPE,
};
use crate::rootfs::erofs_rootfs::is_erofs_multi_layer;
use crate::share_fs::{NydusShareFs, ShareFs};
use oci_spec::runtime as oci;

const ROOTFS: &str = "rootfs";
pub const HYBRID_ROOTFS_LOWER_DIR: &str = "rootfs_lower";
const TYPE_OVERLAY_FS: &str = "overlay";

#[async_trait]
pub trait Rootfs: Send + Sync {
    async fn get_guest_rootfs_path(&self) -> Result<String>;
    async fn get_rootfs_mount(&self) -> Result<Vec<oci::Mount>>;
    async fn get_storage(&self) -> Option<Vec<Storage>>;
    async fn cleanup(&self, device_manager: &RwLock<DeviceManager>) -> Result<()>;
    async fn get_device_ids(&self) -> Result<Vec<String>>;
}

#[derive(Default)]
struct RootFsResourceInner {
    rootfs: Vec<Arc<dyn Rootfs>>,
}

pub struct RootFsResource {
    inner: Arc<RwLock<RootFsResourceInner>>,
}

impl Default for RootFsResource {
    fn default() -> Self {
        Self::new()
    }
}

impl RootFsResource {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(RootFsResourceInner::default())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handler_rootfs(
        &self,
        share_fs: &Option<Arc<dyn ShareFs>>,
        nydus_share_fs: &Option<Arc<dyn NydusShareFs>>,
        device_manager: &RwLock<DeviceManager>,
        h: &dyn Hypervisor,
        sid: &str,
        cid: &str,
        root: &oci::Root,
        bundle_path: &str,
        rootfs_mounts: &[Mount],
        annotations: &HashMap<String, String>,
    ) -> Result<Arc<dyn Rootfs>> {
        match rootfs_mounts {
            // if rootfs_mounts is empty
            [] => {
                if let Some(share_fs) = share_fs {
                    // handle share fs rootfs
                    Ok(Arc::new(
                        share_fs_rootfs::ShareFsRootfs::new(
                            share_fs,
                            cid,
                            root.path().display().to_string().as_str(),
                            None,
                        )
                        .await
                        .context("new share fs rootfs")?,
                    ))
                } else {
                    Err(anyhow!("share fs is unavailable"))
                }
            }
            _ if is_erofs_multi_layer(rootfs_mounts) => {
                info!(
                    sl!(),
                    "handling multi-layer erofs rootfs with {} mounts",
                    rootfs_mounts.len()
                );

                let multi_layer =
                    ErofsMultiLayerRootfs::new(device_manager, sid, cid, rootfs_mounts, share_fs)
                        .await
                        .context("new multi-layer erofs rootfs")?;

                let ret = Arc::new(multi_layer);
                let mut inner = self.inner.write().await;
                inner.rootfs.push(ret.clone());
                Ok(ret)
            }
            _ if is_single_layer_rootfs(rootfs_mounts) => {
                // Safe as single_layer_rootfs must have one layer
                let layer = &rootfs_mounts[0];
                let mut inner = self.inner.write().await;

                // Raw block virtual volumes (e.g. a nydus tarfs block export)
                // describe a host-side block file and are handled through the
                // generic block rootfs path below; the guest-pull handler
                // only supports `image_guest_pull`.
                if is_guest_pull_volume(share_fs, layer) && !is_block_virtual_volume(layer) {
                    let mount_options = layer.options.clone();
                    let virtual_volume: Arc<dyn Rootfs> = Arc::new(
                        VirtualVolume::new(cid, annotations, mount_options.to_vec())
                            .await
                            .context("kata virtual volume failed.")?,
                    );
                    return Ok(virtual_volume);
                }

                let rootfs = if let Some((dev_id, layer)) = is_block_rootfs(layer) {
                    // handle block rootfs
                    info!(sl!(), "block device: {}", dev_id);
                    let block_rootfs: Arc<dyn Rootfs> = Arc::new(
                        block_rootfs::BlockRootfs::new(device_manager, sid, cid, dev_id, &layer)
                            .await
                            .context("new block rootfs")?,
                    );
                    Ok(block_rootfs)
                } else if let Some(share_fs) = share_fs {
                    // handle nydus rootfs (unified implementation for both inline and standalone modes)
                    let share_rootfs: Arc<dyn Rootfs> = if layer.fs_type == NYDUS_ROOTFS_TYPE {
                        Arc::new(
                            nydus_rootfs::NydusRootfs::new(
                                device_manager,
                                share_fs,
                                nydus_share_fs,
                                h,
                                sid,
                                cid,
                                layer,
                            )
                            .await
                            .context("new nydus rootfs")?,
                        )
                    }
                    // handle sharefs rootfs
                    else {
                        Arc::new(
                            share_fs_rootfs::ShareFsRootfs::new(
                                share_fs,
                                cid,
                                bundle_path,
                                Some(layer),
                            )
                            .await
                            .context("new share fs rootfs")?,
                        )
                    };
                    Ok(share_rootfs)
                } else {
                    Err(anyhow!("unsupported rootfs {:?}", layer))
                }?;
                inner.rootfs.push(rootfs.clone());
                Ok(rootfs)
            }
            _ => Err(anyhow!(
                "unsupported rootfs mounts count {}",
                rootfs_mounts.len()
            )),
        }
    }

    pub async fn dump(&self) {
        let inner = self.inner.read().await;
        for r in &inner.rootfs {
            info!(
                sl!(),
                "rootfs {:?}: count {}",
                r.get_guest_rootfs_path().await,
                Arc::strong_count(r)
            );
        }
    }
}

fn is_single_layer_rootfs(rootfs_mounts: &[Mount]) -> bool {
    rootfs_mounts.len() == 1
}

pub fn is_guest_pull_volume(
    share_fs: &Option<Arc<dyn ShareFs>>,
    m: &kata_types::mount::Mount,
) -> bool {
    share_fs.is_none() && is_kata_virtual_volume(m)
}

#[cfg(test)]
mod tests {
    use super::is_block_rootfs;
    use super::is_guest_pull_volume;
    use crate::rootfs::virtual_volume::is_block_virtual_volume;
    use kata_types::mount::{
        KataVirtualVolume, Mount, KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL,
        KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK, KATA_VIRTUAL_VOLUME_PREFIX,
    };
    use std::path::PathBuf;

    /// A raw block virtual volume must not be dispatched to the guest-pull
    /// only virtual volume handler: it is routed to the generic block rootfs
    /// path instead.
    #[test]
    fn test_raw_block_volume_bypasses_guest_pull_dispatch() {
        let block_file = tempfile::NamedTempFile::new().unwrap();
        let virt_volume = KataVirtualVolume {
            volume_type: KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK.to_string(),
            source: block_file.path().display().to_string(),
            fs_type: "erofs".to_string(),
            options: vec!["ro".to_string()],
            ..Default::default()
        };
        let mount = Mount {
            source: "overlay".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "fuse.nydus-overlayfs".to_string(),
            options: vec![format!(
                "{}{}",
                KATA_VIRTUAL_VOLUME_PREFIX,
                virt_volume.to_base64().unwrap()
            )],
            ..Default::default()
        };

        // Without shared fs, the mount looks like a guest-pull volume ...
        assert!(is_guest_pull_volume(&None, &mount));
        // ... but the raw block volume is kept out of the guest-pull
        // dispatch (this mirrors the dispatch condition in
        // handler_rootfs) and reaches the block rootfs path instead.
        let enters_guest_pull =
            is_guest_pull_volume(&None, &mount) && !is_block_virtual_volume(&mount);
        assert!(!enters_guest_pull);
        assert!(is_block_rootfs(&mount).is_some());

        // A guest-pull volume still goes through the guest-pull dispatch.
        let guest_pull = KataVirtualVolume {
            volume_type: KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL.to_string(),
            source: "registry.example.com/image:tag".to_string(),
            ..Default::default()
        };
        let mount = Mount {
            source: "overlay".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "overlay".to_string(),
            options: vec![format!(
                "{}{}",
                KATA_VIRTUAL_VOLUME_PREFIX,
                guest_pull.to_base64().unwrap()
            )],
            ..Default::default()
        };
        assert!(is_guest_pull_volume(&None, &mount));
        assert!(!is_block_virtual_volume(&mount));
    }
}
