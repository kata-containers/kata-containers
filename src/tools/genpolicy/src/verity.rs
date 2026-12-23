// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

//! dm-verity root hash computation.
//!
//! genpolicy needs to predict the dm-verity root hash that the host's EROFS
//! snapshotter will produce for an image layer, so that the generated policy can
//! bind each layer to its content rather than merely requiring that *some*
//! verity device be present.
//!
//! The hash tree is built by `veritysetup format` from cryptsetup, the reference
//! dm-verity implementation, with the parameters containerd's differ uses (hash
//! type 1, sha256, containerd's salt). Only the root hash is kept; the tree itself
//! is written to a temporary file and discarded.

use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::process::Command;

/// Size of a sha256 digest, in bytes.
const DIGEST_SIZE: usize = 32;

/// dm-verity block size used by containerd's EROFS differ in its default
/// (`--tar=f`) mode, which is the mode kata-deploy configures.
pub const DEFAULT_BLOCK_SIZE: usize = 4096;

/// The all-zero salt containerd's differ formats layers with. Mirrors
/// `CONTAINERD_DEFAULT_DMVERITY_SALT` in `kata-types::gpt_disk`, expressed here
/// as raw bytes because that constant is a hex string.
pub const CONTAINERD_DEFAULT_SALT: [u8; 32] = [0u8; 32];

/// containerd's differ writes a dm-verity superblock at the hash offset, ahead of the hash tree.
pub const CONTAINERD_NO_SUPERBLOCK: bool = false;

/// `CONTAINERD_DEFAULT_SALT` as the hex string the agent's dm-verity options carry.
pub fn containerd_default_salt_hex() -> String {
    hex(&CONTAINERD_DEFAULT_SALT)
}

/// Fail unless `veritysetup` can run.
pub fn check_installed() -> Result<()> {
    let output = Command::new("veritysetup")
        .arg("--version")
        .output()
        .map_err(|e| anyhow!("failed to run veritysetup (is cryptsetup installed?): {e}"))?;
    if !output.status.success() {
        bail!(
            "veritysetup --version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Compute the dm-verity root hash of `path`, as lowercase hex.
///
/// `path` must be a whole number of data blocks: `veritysetup` ignores a trailing
/// partial block, which would leave those bytes unverified.
pub fn root_hash(
    path: &Path,
    data_block_size: usize,
    hash_block_size: usize,
    salt: &[u8],
) -> Result<String> {
    if data_block_size == 0 || hash_block_size < DIGEST_SIZE {
        return Err(anyhow!(
            "invalid dm-verity geometry: data block {data_block_size}, hash block {hash_block_size}"
        ));
    }

    let len = std::fs::metadata(path)
        .map_err(|e| anyhow!("failed to stat {} for hashing: {e}", path.display()))?
        .len();
    if len == 0 {
        bail!("cannot compute a root hash over an empty file");
    }
    if len % data_block_size as u64 != 0 {
        bail!(
            "{} is {len} bytes, not a whole number of {data_block_size}-byte blocks",
            path.display()
        );
    }

    let temp_dir = tempfile::tempdir()?;
    let hash_tree = temp_dir.path().join("hash-tree");
    let root_hash_file = temp_dir.path().join("root-hash");
    let output = Command::new("veritysetup")
        .arg("format")
        .arg(path)
        .arg(&hash_tree)
        .arg("--format=1")
        .arg("--hash=sha256")
        .arg(format!("--data-block-size={data_block_size}"))
        .arg(format!("--hash-block-size={hash_block_size}"))
        .arg(format!("--salt={}", hex(salt)))
        .arg("--no-superblock")
        .arg(format!("--root-hash-file={}", root_hash_file.display()))
        .output()
        .map_err(|e| anyhow!("failed to run veritysetup: {e}"))?;
    if !output.status.success() {
        bail!(
            "veritysetup format failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let hash = std::fs::read_to_string(&root_hash_file)?.trim().to_string();
    if hash.len() != 2 * DIGEST_SIZE || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("veritysetup returned an unexpected root hash {hash:?}");
    }
    Ok(hash.to_ascii_lowercase())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// The tests that run `veritysetup` are skipped where cryptsetup is not installed.
    fn veritysetup_missing() -> bool {
        let missing = check_installed().is_err();
        if missing {
            eprintln!("skipping: veritysetup not found");
        }
        missing
    }

    /// Writes a deterministic 3000-block file: block `i` is the little-endian
    /// u32 `i` repeated to fill 4096 bytes. The golden hashes below were taken
    /// from `veritysetup format` over this exact content.
    fn deterministic_image(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("det.img");
        let mut f = std::fs::File::create(&path).unwrap();
        for i in 0u32..3000 {
            let word = i.to_le_bytes();
            let block: Vec<u8> = word.iter().copied().cycle().take(4096).collect();
            f.write_all(&block).unwrap();
        }
        f.flush().unwrap();
        path
    }

    /// Golden vector for the layout containerd uses in its default tar mode.
    /// Produced by:
    ///   veritysetup format det.img det.hash --data-block-size=4096 \
    ///       --hash-block-size=4096 --salt=00..00 --no-superblock
    #[test]
    fn root_hash_matches_veritysetup_at_4096() {
        if veritysetup_missing() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let img = deterministic_image(dir.path());
        assert_eq!(
            root_hash(&img, 4096, 4096, &CONTAINERD_DEFAULT_SALT).unwrap(),
            "b66f087933ddbac8aca3c62359bbd9ff87372c30d86dbb6bfcd4b8ae369367eb"
        );
    }

    /// Same content under the 512-byte layout containerd forces in tar-index
    /// mode. We do not use that mode today, but the geometry must stay
    /// correct so that enabling it later is a configuration change only.
    #[test]
    fn root_hash_matches_veritysetup_at_512() {
        if veritysetup_missing() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let img = deterministic_image(dir.path());
        assert_eq!(
            root_hash(&img, 512, 512, &CONTAINERD_DEFAULT_SALT).unwrap(),
            "94c67a2d2b46e669032d74bcdf3571cc128c306281e4ae6deb07ff62011c7dee"
        );
    }

    /// The salt is prefixed to every hashed block, so a different salt must
    /// yield a different root hash. Without this, a policy generated against
    /// containerd's default salt would silently match a device formatted with
    /// any other salt.
    #[test]
    fn salt_changes_the_root_hash() {
        if veritysetup_missing() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let img = deterministic_image(dir.path());
        let zero = root_hash(&img, 4096, 4096, &CONTAINERD_DEFAULT_SALT).unwrap();
        let other = root_hash(&img, 4096, 4096, &[0xabu8; 32]).unwrap();
        assert_ne!(zero, other);
    }

    /// `veritysetup` ignores a trailing partial block, so such a file must be rejected
    /// rather than hashed with its last bytes left unverified.
    #[test]
    fn unaligned_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("unaligned.img");
        std::fs::write(&img, vec![0u8; 4097]).unwrap();
        assert!(root_hash(&img, 4096, 4096, &CONTAINERD_DEFAULT_SALT).is_err());
    }

    /// An empty file has no data blocks and therefore no root hash; returning
    /// some default would let a zero-length layer masquerade as verified.
    #[test]
    fn empty_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.img");
        std::fs::write(&empty, b"").unwrap();
        assert!(root_hash(&empty, 4096, 4096, &CONTAINERD_DEFAULT_SALT).is_err());
    }

    /// Expected value from `veritysetup format` (zero salt, 4096-byte blocks). A single
    /// block has no hash levels, so its root hash is the salted hash of the block itself;
    /// EROFS images of empty or tiny layers are exactly one block.
    #[test]
    fn single_block_root_hash_matches_veritysetup() {
        if veritysetup_missing() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("one.img");
        let mut data = b"hello world".to_vec();
        data.resize(4096, 0);
        std::fs::write(&img, &data).unwrap();
        assert_eq!(
            root_hash(&img, 4096, 4096, &CONTAINERD_DEFAULT_SALT).unwrap(),
            "e3435dc48237ba3feb707c14adb3de071a5efb13808e805a6734c67a8d0b6781"
        );
    }

    /// Guard the geometry validation: a zero data block size would divide by
    /// zero and a hash block smaller than a digest could never hold one.
    #[test]
    fn invalid_geometry_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("x.img");
        std::fs::write(&img, vec![0u8; 4096]).unwrap();
        assert!(root_hash(&img, 0, 4096, &CONTAINERD_DEFAULT_SALT).is_err());
        assert!(root_hash(&img, 4096, 16, &CONTAINERD_DEFAULT_SALT).is_err());
    }
}
