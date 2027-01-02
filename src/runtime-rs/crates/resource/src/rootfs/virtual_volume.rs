// Copyright (c) 2024-2025 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::Path;
use std::str::FromStr;
use std::{collections::HashMap, path::PathBuf};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use oci_spec::runtime as oci;
use tokio::sync::RwLock;

use agent::Storage;
use hypervisor::device::device_manager::DeviceManager;
use kata_types::{
    annotations,
    container::ContainerType,
    mount::{
        KataVirtualVolume, KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL,
        KATA_VIRTUAL_VOLUME_IMAGE_RAW_BLOCK, KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK,
        KATA_VIRTUAL_VOLUME_PREFIX,
    },
};

/// Image guest-pull related consts
const KUBERNETES_CRI_IMAGE_NAME: &str = "io.kubernetes.cri.image-name";
const KUBERNETES_CRIO_IMAGE_NAME: &str = "io.kubernetes.cri-o.ImageName";
const KATA_VIRTUAL_VOLUME_TYPE_OVERLAY_FS: &str = "overlay";
const KATA_GUEST_ROOT_SHARED_FS: &str = "/run/kata-containers/";

const CRI_CONTAINER_TYPE_KEY_LIST: &[&str] = &[
    // cri containerd
    annotations::cri_containerd::CONTAINER_TYPE_LABEL_KEY,
    // cri-o
    annotations::crio::CONTAINER_TYPE_LABEL_KEY,
];

/// Retrieves the image reference from OCI spec annotations.
///
/// It checks known Kubernetes CRI and CRI-O annotation keys for the container type.
/// If the container is a PodSandbox, it returns "pause".
/// Otherwise, it attempts to find the image name using the appropriate Kubernetes
/// annotation key.
///
/// If no container type annotation is found (SingleContainer case), it falls back to
/// checking for image name annotations directly. This supports standalone container
/// runtimes like nerdctl that may only provide the image name annotation.
pub fn get_image_reference(spec_annotations: &HashMap<String, String>) -> Result<&str> {
    info!(
        sl!(),
        "get image reference from spec annotation: {:?}", spec_annotations
    );
    for &key in CRI_CONTAINER_TYPE_KEY_LIST {
        if let Some(type_value) = spec_annotations.get(key) {
            if let Ok(container_type) = ContainerType::from_str(type_value) {
                return match container_type {
                    ContainerType::PodSandbox => Ok("pause"),
                    _ => {
                        let image_name_key = if key == annotations::crio::CONTAINER_TYPE_LABEL_KEY {
                            KUBERNETES_CRIO_IMAGE_NAME
                        } else {
                            KUBERNETES_CRI_IMAGE_NAME
                        };

                        spec_annotations
                            .get(image_name_key)
                            .map(AsRef::as_ref)
                            .ok_or_else(|| anyhow!("get image reference failed"))
                    }
                };
            }
        }
    }

    // Fallback for SingleContainer case: if no container type annotation is found,
    // try to get image name directly. This supports standalone container runtimes
    // (e.g., nerdctl) that may only provide the image name annotation without the
    // container type annotation.
    if let Some(image_name) = spec_annotations.get(KUBERNETES_CRI_IMAGE_NAME) {
        info!(
            sl!(),
            "Found image name without container type annotation (SingleContainer): {}", image_name
        );
        return Ok(image_name.as_str());
    }

    if let Some(image_name) = spec_annotations.get(KUBERNETES_CRIO_IMAGE_NAME) {
        info!(
            sl!(),
            "Found CRI-O image name without container type annotation (SingleContainer): {}",
            image_name
        );
        return Ok(image_name.as_str());
    }

    Err(anyhow!("no target image reference found"))
}

/// Handles storage configuration for KataVirtualVolume based on its type.
/// Specifically processes `KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL` type.
/// Processes a virtual volume specifically for image guest-pull scenarios.
/// It adds the image reference to an agent.Storage.
fn handle_virtual_volume_storage(
    cid: &str,
    annotations: &HashMap<String, String>,
    virt_volume: &KataVirtualVolume,
) -> Result<agent::Storage> {
    if virt_volume.volume_type.as_str() == KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL {
        // get container image reference
        let image_ref = get_image_reference(annotations).context("get image reference failed.")?;

        // build the agent Storage Object
        Ok(agent::Storage {
            source: image_ref.to_string(),
            driver: KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL.to_string(),
            driver_options: Vec::new(),
            fs_type: KATA_VIRTUAL_VOLUME_TYPE_OVERLAY_FS.to_string(),
            mount_point: Path::new(KATA_GUEST_ROOT_SHARED_FS)
                .join(cid)
                .join("rootfs")
                .display()
                .to_string(),
            ..Default::default()
        })
    } else {
        Err(anyhow!(
            "Error in handle virtual volume storage with unsupported type: {:?}",
            virt_volume.volume_type
        ))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct VirtualVolume {
    guest_path: PathBuf,
    storages: Vec<agent::Storage>,
}

impl VirtualVolume {
    #[allow(dead_code)]
    pub(crate) async fn new(
        cid: &str,
        annotations: &HashMap<String, String>,
        options: Vec<String>,
    ) -> Result<Self> {
        let mut volumes = Vec::new();

        // It's ensured that the virtual volume info is indeed existing in the options, as pre-check with `is_kata_virtual_volume()` is done.
        for o in options.iter() {
            // Iterate over reference to avoid consuming options
            if let Some(stripped_str) = o.strip_prefix(KATA_VIRTUAL_VOLUME_PREFIX) {
                // Ensure `from_base64` provides a descriptive error on failure
                let virt_volume = KataVirtualVolume::from_base64(stripped_str).context(format!(
                    "Failed to decode KataVirtualVolume from base64: {stripped_str}"
                ))?;

                let vol = handle_virtual_volume_storage(cid, annotations, &virt_volume)
                    .context("Failed to handle virtual volume storage object")?;
                volumes.push(vol);

                // As there's only one virtual volume supported, when the first one is hit, just break the iteration.
                break;
            }
        }

        let guest_path = Path::new(KATA_GUEST_ROOT_SHARED_FS)
            .join(cid)
            .join("rootfs")
            .to_path_buf();

        Ok(VirtualVolume {
            guest_path,
            storages: volumes,
        })
    }
}

#[async_trait]
impl super::Rootfs for VirtualVolume {
    async fn get_guest_rootfs_path(&self) -> Result<String> {
        Ok(self.guest_path.display().to_string().clone())
    }

    async fn get_rootfs_mount(&self) -> Result<Vec<oci::Mount>> {
        Ok(vec![])
    }

    async fn get_storage(&self) -> Option<Vec<Storage>> {
        Some(self.storages.clone())
    }

    async fn get_device_ids(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn cleanup(&self, _device_manager: &RwLock<DeviceManager>) -> Result<()> {
        Ok(())
    }
}

pub fn is_kata_virtual_volume(m: &kata_types::mount::Mount) -> bool {
    let options = m.options.clone();
    options
        .iter()
        .any(|o| o.starts_with(&KATA_VIRTUAL_VOLUME_PREFIX.to_owned()))
}

/// Get the raw block Kata virtual volume carried by a mount, if any.
///
/// The `image_raw_block` and `layer_raw_block` volume types describe a
/// host-side raw block image file (e.g. a nydus tarfs block export) that can
/// be attached as a block device and mounted read-only as a rootfs lower.
/// The volume metadata is embedded in the mount options as a base64 encoded
/// `KataVirtualVolume`, and the presented mount may be an overlay placeholder
/// whose own source does not point at the block file, so the block file has
/// to be resolved from the volume metadata.
pub fn get_raw_block_virtual_volume(m: &kata_types::mount::Mount) -> Option<KataVirtualVolume> {
    m.options.iter().find_map(|o| {
        o.strip_prefix(KATA_VIRTUAL_VOLUME_PREFIX)
            .and_then(
                |stripped| match KataVirtualVolume::from_base64_and_validate(stripped) {
                    Ok(virt_volume)
                        if virt_volume.volume_type.as_str()
                            == KATA_VIRTUAL_VOLUME_IMAGE_RAW_BLOCK
                            || virt_volume.volume_type.as_str()
                                == KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK =>
                    {
                        Some(virt_volume)
                    }
                    _ => None,
                },
            )
    })
}

/// Whether the mount carries a raw block (`image_raw_block` or
/// `layer_raw_block`) Kata virtual volume.
pub fn is_block_virtual_volume(m: &kata_types::mount::Mount) -> bool {
    get_raw_block_virtual_volume(m).is_some()
}

#[cfg(test)]
mod tests {
    use crate::rootfs::virtual_volume::{
        KATA_GUEST_ROOT_SHARED_FS, KATA_VIRTUAL_VOLUME_PREFIX, KATA_VIRTUAL_VOLUME_TYPE_OVERLAY_FS,
    };

    use super::get_image_reference;
    use super::VirtualVolume;
    use super::{get_raw_block_virtual_volume, is_block_virtual_volume};
    use kata_types::mount::{
        KataVirtualVolume, KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL,
        KATA_VIRTUAL_VOLUME_IMAGE_NYDUS_BLOCK, KATA_VIRTUAL_VOLUME_IMAGE_RAW_BLOCK,
        KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK,
    };
    use std::{collections::HashMap, path::Path, path::PathBuf};

    #[test]
    fn test_get_image_ref() {
        // Test Standard cri-containerd image name
        let mut annotations_x = HashMap::new();
        annotations_x.insert(
            "io.kubernetes.cri.container-type".to_string(),
            "container".to_string(),
        );
        annotations_x.insert(
            "io.kubernetes.cri.image-name".to_string(),
            "example-image-x".to_string(),
        );
        let image_ref_result_crio = get_image_reference(&annotations_x);
        assert!(image_ref_result_crio.is_ok());
        assert_eq!(image_ref_result_crio.unwrap(), "example-image-x");

        // Test cri-o image name
        let mut annotations_crio = HashMap::new();
        annotations_crio.insert(
            "io.kubernetes.cri-o.ContainerType".to_string(),
            "container".to_string(),
        );
        annotations_crio.insert(
            "io.kubernetes.cri-o.ImageName".to_string(),
            "example-image-y".to_string(),
        );
        let image_ref_result_crio = get_image_reference(&annotations_crio);
        assert!(image_ref_result_crio.is_ok());
        assert_eq!(image_ref_result_crio.unwrap(), "example-image-y");

        // Test PodSandbox type
        let mut annotations_pod_sandbox = HashMap::new();
        annotations_pod_sandbox.insert(
            "io.kubernetes.cri.container-type".to_string(),
            "sandbox".to_string(),
        );
        let image_ref_result_pod_sandbox = get_image_reference(&annotations_pod_sandbox);
        assert!(image_ref_result_pod_sandbox.is_ok());
        assert_eq!(image_ref_result_pod_sandbox.unwrap(), "pause");
        // Test SingleContainer fallback (no container type annotation)
        let mut annotations_single = HashMap::new();
        annotations_single.insert(
            "io.kubernetes.cri.image-name".to_string(),
            "example-image-single".to_string(),
        );
        let image_ref_result_single = get_image_reference(&annotations_single);
        assert!(image_ref_result_single.is_ok());
        assert_eq!(image_ref_result_single.unwrap(), "example-image-single");

        // Test SingleContainer fallback with CRI-O annotation
        let mut annotations_single_crio = HashMap::new();
        annotations_single_crio.insert(
            "io.kubernetes.cri-o.ImageName".to_string(),
            "example-image-single-crio".to_string(),
        );
        let image_ref_result_single_crio = get_image_reference(&annotations_single_crio);
        assert!(image_ref_result_single_crio.is_ok());
        assert_eq!(
            image_ref_result_single_crio.unwrap(),
            "example-image-single-crio"
        );
    }

    #[tokio::test]
    async fn test_virtual_volume_new_success() {
        let virt_vol = KataVirtualVolume {
            volume_type: KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL.to_string(),
            source: KATA_VIRTUAL_VOLUME_TYPE_OVERLAY_FS.to_owned(),
            ..Default::default()
        };
        let encoded_vol = virt_vol.to_base64().unwrap();
        let options = vec![format!("{}{}", KATA_VIRTUAL_VOLUME_PREFIX, encoded_vol)];

        let mut annotations = HashMap::new();
        annotations.insert(
            "io.kubernetes.cri.container-type".to_string(),
            "container".to_string(),
        );
        annotations.insert(
            "io.kubernetes.cri.image-name".to_string(),
            "example-image-x".to_string(),
        );

        let cid = "4adf90201";
        let result = VirtualVolume::new(cid, &annotations, options).await;
        assert!(result.is_ok());
        let virt_vol_obj = result.unwrap();

        // 1. Verify guest_path
        let expected_guest_path = Path::new(KATA_GUEST_ROOT_SHARED_FS)
            .join(cid)
            .join("rootfs");
        assert_eq!(virt_vol_obj.guest_path, expected_guest_path);

        // 2. Verify storages vector length
        assert_eq!(virt_vol_obj.storages.len(), 1);

        // 3. Verify the content of the AgentStorage object
        let storage = &virt_vol_obj.storages[0];

        assert_eq!(storage.source, "example-image-x".to_string());
        assert_eq!(storage.driver, KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL);
        assert!(storage.driver_options.is_empty());
        assert_eq!(storage.fs_type, KATA_VIRTUAL_VOLUME_TYPE_OVERLAY_FS);

        let expected_mount_point = Path::new(KATA_GUEST_ROOT_SHARED_FS)
            .join(cid)
            .join("rootfs")
            .display()
            .to_string();
        assert_eq!(storage.mount_point, expected_mount_point);
    }

    fn encoded_volume_options(virt_volume: &KataVirtualVolume) -> Vec<String> {
        vec![format!(
            "{}{}",
            KATA_VIRTUAL_VOLUME_PREFIX,
            virt_volume.to_base64().unwrap()
        )]
    }

    #[test]
    fn test_is_block_virtual_volume_predicate() {
        let mount_with_volume = |virt_volume: KataVirtualVolume| kata_types::mount::Mount {
            source: "overlay".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "fuse.nydus-overlayfs".to_string(),
            options: encoded_volume_options(&virt_volume),
            ..Default::default()
        };

        // Raw block volume types match.
        for volume_type in [
            KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK,
            KATA_VIRTUAL_VOLUME_IMAGE_RAW_BLOCK,
        ] {
            let virt_volume = KataVirtualVolume {
                volume_type: volume_type.to_string(),
                source: "/path/to/layer.disk".to_string(),
                fs_type: "erofs".to_string(),
                options: vec!["ro".to_string()],
                ..Default::default()
            };
            let mount = mount_with_volume(virt_volume.clone());
            assert!(is_block_virtual_volume(&mount), "{} matches", volume_type);
            assert_eq!(
                get_raw_block_virtual_volume(&mount).unwrap().source,
                "/path/to/layer.disk"
            );
        }

        // Guest-pull and nydus-block volume types do not match.
        for volume_type in [
            KATA_VIRTUAL_VOLUME_IMAGE_GUEST_PULL,
            KATA_VIRTUAL_VOLUME_IMAGE_NYDUS_BLOCK,
        ] {
            let virt_volume = KataVirtualVolume::new(volume_type.to_string());
            let mount = mount_with_volume(virt_volume);
            assert!(!is_block_virtual_volume(&mount), "{} no match", volume_type);
        }

        // Malformed base64 metadata does not match.
        let mount = kata_types::mount::Mount {
            source: "overlay".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "fuse.nydus-overlayfs".to_string(),
            options: vec![format!("{}not-base64!!", KATA_VIRTUAL_VOLUME_PREFIX)],
            ..Default::default()
        };
        assert!(!is_block_virtual_volume(&mount));

        // A raw block volume without a source device does not match
        // (rejected by the volume validation).
        let virt_volume = KataVirtualVolume {
            volume_type: KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK.to_string(),
            ..Default::default()
        };
        let mount = mount_with_volume(virt_volume);
        assert!(!is_block_virtual_volume(&mount));

        // No volume metadata option at all does not match.
        let mount = kata_types::mount::Mount {
            source: "/path/to/rootfs".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "erofs".to_string(),
            ..Default::default()
        };
        assert!(!is_block_virtual_volume(&mount));
    }
}
