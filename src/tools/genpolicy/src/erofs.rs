// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

//! Reconstruction of the EROFS layer image that containerd's differ builds on
//! the host, so that genpolicy can predict its dm-verity root hash.
//!
//! The host side is `plugins/diff/erofs` in containerd. For each image layer it
//! decompresses the registry blob and pipes the tar into `mkfs.erofs`, then
//! formats the result with dm-verity. Because every input to `mkfs.erofs` is
//! pinned -- build timestamp, tar ordering, and the filesystem UUID -- the
//! resulting image is a pure function of the layer content, and we can rebuild
//! it here and hash it.
//!
//! This is deliberately an exact reproduction of containerd's command line
//! rather than an equivalent one: any divergence produces a different root hash
//! and therefore a policy that denies every pod, so the argv is treated as an
//! interface and asserted on in the tests below.

use anyhow::{anyhow, bail, Result};
use log::{debug, info};
use serde::{Deserialize, Serialize};
use sha1::Digest;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// How the nodes' containerd builds a layer's EROFS image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mkfs {
    /// The erofs-utils version of the nodes' `mkfs.erofs`.
    pub version: String,
    /// containerd's fixed `mkfs.erofs` options followed by the differ's `mkfs_options`.
    pub options: Vec<String>,
}

/// Namespace UUID used by containerd when deriving a layer's filesystem UUID.
/// This is RFC 4122's standard URL namespace.
const UUID_NAMESPACE_URL: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];

/// Derive the filesystem UUID containerd assigns to a layer's EROFS image.
///
/// containerd computes `uuid.NewSHA1(uuid.NameSpaceURL, []byte("erofs:blobs/"+desc.Digest))`,
/// a version 5 UUID over the layer's digest as listed in the image manifest, i.e.
/// the digest of the layer blob, compressed or not. This is not the diff_id: two
/// images sharing a layer's uncompressed content but compressing it differently
/// get different UUIDs and therefore different root hashes.
pub fn layer_uuid(layer_digest: &str) -> String {
    let mut hasher = sha1::Sha1::new();
    hasher.update(UUID_NAMESPACE_URL);
    hasher.update(format!("erofs:blobs/{layer_digest}").as_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 4122: set the version to 5 and the variant to RFC 4122.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let h: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        h[0..4].concat(),
        h[4..6].concat(),
        h[6..8].concat(),
        h[8..10].concat(),
        h[10..16].concat()
    )
}

/// Build the exact `mkfs.erofs` argument list containerd uses for `layer_digest`,
/// excluding the program name.
///
/// `options` are containerd's fixed options followed by the differ's configured
/// `mkfs_options`. containerd appends its own `-U` after them, so they must not set one.
pub fn mkfs_args(options: &[String], image_path: &Path, layer_digest: &str) -> Result<Vec<String>> {
    if let Some(uuid) = options.iter().find(|o| o.starts_with("-U")) {
        bail!("the mkfs.erofs options must not set the UUID, but have {uuid:?}");
    }
    let mut args = options.to_vec();
    args.push("-U".to_string());
    args.push(layer_uuid(layer_digest));
    args.push(image_path.to_string_lossy().into_owned());
    Ok(args)
}

/// The build time that the last `-T` in `options` sets.
fn build_time(options: &[String]) -> Result<u64> {
    let mut time = None;
    let mut options = options.iter();
    while let Some(option) = options.next() {
        let value = match option.strip_prefix("-T") {
            Some("") => options.next().map(String::as_str),
            Some(value) => Some(value),
            None => continue,
        };
        time = Some(
            value
                // mkfs.erofs reads a leading 0 as octal or hex.
                .filter(|v| *v == "0" || v.starts_with(|c| matches!(c, '1'..='9')))
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| anyhow!("invalid mkfs.erofs build time after {option:?}"))?,
        );
    }
    time.ok_or_else(|| {
        anyhow!("the mkfs.erofs options must set the build time with -T, or the image is not reproducible")
    })
}

/// The root directory entry containerd's `mkfs.erofs` makes up for a layer whose tar has none.
///
/// `mkfs.erofs` gives such a root mode 0777 and the build time, and since erofs-utils 1.9
/// the uid and gid of its caller, which is root for containerd. Adding this entry to such
/// a layer builds the same image whoever runs `genpolicy`.
fn root_entry_header(mtime: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.as_old_mut().name[..2].copy_from_slice(b"./");
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o777);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(mtime);
    header.set_size(0);
    header.set_cksum();
    header
}

/// Whether the tar has an entry for its root directory (`./`, `.` or `/`).
fn has_root_entry(tar_path: &Path) -> Result<bool> {
    let file = std::fs::File::open(tar_path)
        .map_err(|e| anyhow!("failed to open {}: {e}", tar_path.display()))?;
    let mut archive = tar::Archive::new(file);
    for entry in archive.entries()? {
        let entry = entry?;
        let path = entry.path_bytes();
        let mut path: &[u8] = &path;
        while let Some(stripped) = path.strip_suffix(b"/") {
            path = stripped;
        }
        if path.is_empty() || path == b"." {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fail unless `mkfs.erofs` is from erofs-utils `expected`: other versions can build different
/// images for some layers.
pub fn check_version(expected: &str) -> Result<()> {
    let output = Command::new("mkfs.erofs")
        .arg("-V")
        .output()
        .map_err(|e| anyhow!("failed to run mkfs.erofs (is erofs-utils installed?): {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let installed = parse_version(&stdout)
        .ok_or_else(|| anyhow!("unexpected mkfs.erofs -V output: {stdout:?}"))?;
    if installed != expected {
        bail!(
            "mkfs.erofs is from erofs-utils {installed}, but the nodes use {expected}; \
             other versions can build different layer images"
        );
    }
    Ok(())
}

fn parse_version(output: &str) -> Option<&str> {
    output
        .lines()
        .next()?
        .strip_prefix("mkfs.erofs (erofs-utils) ")
        .map(str::trim)
}

/// Build the EROFS image for a decompressed layer tarball and return its path.
///
/// `mkfs.erofs` reads the tar from a pipe, exactly as containerd's differ feeds
/// it from the decompressing reader.
pub fn build_layer_image(
    decompressed_tar: &Path,
    layer_digest: &str,
    mkfs: &Mkfs,
    output_dir: &Path,
) -> Result<PathBuf> {
    let image_path = output_dir.join("layer.erofs");
    let args = mkfs_args(&mkfs.options, &image_path, layer_digest)?;
    debug!("build_layer_image: mkfs.erofs {}", args.join(" "));

    let root_entry = if has_root_entry(decompressed_tar)? {
        None
    } else {
        Some(root_entry_header(build_time(&mkfs.options)?))
    };
    let mut tar = std::fs::File::open(decompressed_tar)
        .map_err(|e| anyhow!("failed to open {}: {e}", decompressed_tar.display()))?;

    let mut child = Command::new("mkfs.erofs")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to run mkfs.erofs: {e}"))?;

    let mut stdin = child.stdin.take().expect("mkfs.erofs stdin is piped");
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        if let Some(header) = root_entry {
            stdin.write_all(header.as_bytes())?;
        }
        std::io::copy(&mut tar, &mut stdin)?;
        Ok(())
    });
    let output = child.wait_with_output()?;
    let written = writer
        .join()
        .map_err(|_| anyhow!("writing layer {layer_digest} to mkfs.erofs panicked"))?;

    if !output.status.success() {
        bail!(
            "mkfs.erofs failed for layer {layer_digest}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    written.map_err(|e| anyhow!("failed to write layer {layer_digest} to mkfs.erofs: {e}"))?;

    Ok(image_path)
}

/// Derive the dm-verity root hash the host will compute for an image layer, and the byte offset
/// of its hash area.
pub fn layer_root_hash(
    decompressed_tar: &Path,
    layer_digest: &str,
    mkfs: &Mkfs,
) -> Result<(String, u64)> {
    let temp_dir = tempfile::tempdir()?;
    let image = build_layer_image(decompressed_tar, layer_digest, mkfs, temp_dir.path())?;
    let hash = crate::verity::root_hash(
        &image,
        crate::verity::DEFAULT_BLOCK_SIZE,
        crate::verity::DEFAULT_BLOCK_SIZE,
        &crate::verity::CONTAINERD_DEFAULT_SALT,
    )?;
    // containerd starts the hash area at the first block boundary after the image.
    let block_size = crate::verity::DEFAULT_BLOCK_SIZE as u64;
    let hash_offset = std::fs::metadata(&image)?.len().div_ceil(block_size) * block_size;
    info!("layer_root_hash: layer {layer_digest} -> {hash}, hash offset {hash_offset}");
    Ok((hash, hash_offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// containerd's fixed options followed by the `mkfs_options` kata-deploy configures.
    fn kata_deploy_options() -> Vec<String> {
        [
            "--tar=f",
            "--aufs",
            "--quiet",
            "-Enoinline_data",
            "-b4096",
            "-T0",
            "--mkfs-time",
            "--sort=none",
        ]
        .map(String::from)
        .to_vec()
    }

    /// Golden UUID, cross-checked against Python's
    /// `uuid.uuid5(uuid.NAMESPACE_URL, "erofs:blobs/sha256:deadbeef")`, which is
    /// the same construction as Go's `uuid.NewSHA1(uuid.NameSpaceURL, ...)`.
    #[test]
    fn layer_uuid_matches_containerd() {
        assert_eq!(
            layer_uuid("sha256:deadbeef"),
            "ebc0b188-5b2a-52e0-b4a0-21a192556101"
        );
    }

    /// A version 5 UUID must carry the version nibble and the RFC 4122 variant
    /// bits; getting these wrong yields a UUID mkfs.erofs would still accept but
    /// that differs from containerd's, silently breaking every derived hash.
    #[test]
    fn layer_uuid_is_version_5() {
        let u = layer_uuid("sha256:abc123");
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "5", "version nibble in {u}");
        assert!(
            ["8", "9", "a", "b"].contains(&&u[19..20]),
            "variant nibble in {u}"
        );
    }

    /// Observed golden vector: containerd 2.3.3 (commit aad11006) pulling
    /// `docker.io/library/alpine:3.20` through the erofs differ produced an image
    /// whose `Filesystem UUID` was exactly this value for that layer digest.
    /// This pins the derivation to real, measured containerd behaviour rather
    /// than to our reading of its source.
    #[test]
    fn layer_uuid_matches_observed_containerd_artifact() {
        assert_eq!(
            layer_uuid("sha256:25f1d6b1951ac8eb3740558fe94cb83d377bdadf95fd9f98b50d2e1b96130471"),
            "bbd1bbf7-a4ab-554a-8c54-61915f102522"
        );
    }

    /// Different layers must get different UUIDs, otherwise two layers with the
    /// same content would be indistinguishable in the image.
    #[test]
    fn layer_uuid_is_per_layer() {
        assert_ne!(layer_uuid("sha256:aaa"), layer_uuid("sha256:bbb"));
    }

    /// The argv is an interface with containerd: it must reproduce the differ's
    /// command line exactly, with the layer's `-U` after the configured options.
    #[test]
    fn mkfs_args_reproduce_containerd_command_line() {
        let args = mkfs_args(
            &kata_deploy_options(),
            Path::new("/tmp/layer.erofs"),
            "sha256:deadbeef",
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--tar=f",
                "--aufs",
                "--quiet",
                "-Enoinline_data",
                "-b4096",
                "-T0",
                "--mkfs-time",
                "--sort=none",
                "-U",
                "ebc0b188-5b2a-52e0-b4a0-21a192556101",
                "/tmp/layer.erofs",
            ]
        );
    }

    /// containerd's `-U` would override a configured one, so the layer's UUID must be the only one.
    #[test]
    fn mkfs_args_reject_a_configured_uuid() {
        for uuid in [vec!["-U", "x"], vec!["-Ux"]] {
            let mut options = kata_deploy_options();
            options.extend(uuid.into_iter().map(String::from));
            assert!(mkfs_args(&options, Path::new("/tmp/x"), "sha256:deadbeef").is_err());
        }
    }

    #[test]
    fn build_time_is_the_last_t_option() {
        let time = |options: &[&str]| {
            build_time(
                &options
                    .iter()
                    .copied()
                    .map(String::from)
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(time(&["-T0", "--mkfs-time"]).unwrap(), 0);
        assert_eq!(time(&["-T", "5"]).unwrap(), 5);
        assert_eq!(time(&["-T5", "-T7"]).unwrap(), 7);
        assert!(time(&["--mkfs-time"]).is_err());
        assert!(time(&["-Tx"]).is_err());
        assert!(time(&["-T"]).is_err());
        for ambiguous in ["-T010", "-T+010", "-T0x10"] {
            assert!(time(&[ambiguous]).is_err(), "{ambiguous}");
        }
    }

    #[test]
    fn version_is_read_from_mkfs_banner() {
        let output = "mkfs.erofs (erofs-utils) 1.9.3\navailable compressors: lz4, zstd\n";
        assert_eq!(parse_version(output), Some("1.9.3"));
        assert_eq!(parse_version("mkfs.erofs 1.9.3\n"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn check_version_rejects_another_version() {
        if Command::new("mkfs.erofs").arg("-V").output().is_err() {
            eprintln!("skipping: mkfs.erofs not found");
            return;
        }
        let error = check_version("0.0").unwrap_err().to_string();
        assert!(error.contains("but the nodes use 0.0"), "{error}");
    }

    fn write_tar(paths: &[&str]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut builder = tar::Builder::new(file.reopen().unwrap());
        for path in paths {
            let mut header = tar::Header::new_gnu();
            let name = &mut header.as_old_mut().name;
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
            header.set_size(0);
            header.set_cksum();
            builder.append(&header, std::io::empty()).unwrap();
        }
        builder.finish().unwrap();
        file
    }

    #[test]
    fn root_entry_is_detected_in_any_form() {
        for root in ["./", ".", "/"] {
            let tar = write_tar(&["etc/", root, "usr/"]);
            assert!(has_root_entry(tar.path()).unwrap(), "root entry {root:?}");
        }
        assert!(!has_root_entry(write_tar(&["etc/", "./etc/x/"]).path()).unwrap());
    }

    /// The added entry must read back as the root that `mkfs.erofs` makes up when running as
    /// root: a directory owned by 0:0, mode 0777, at the build time.
    #[test]
    fn root_entry_matches_the_root_mkfs_makes_up() {
        let mut bytes = root_entry_header(1234).as_bytes().to_vec();
        bytes.resize(512 * 3, 0);
        let mut archive = tar::Archive::new(&bytes[..]);
        let mut entries = archive.entries().unwrap();
        let entry = entries.next().unwrap().unwrap();
        let header = entry.header();
        assert_eq!(&*entry.path_bytes(), b"./");
        assert_eq!(header.entry_type(), tar::EntryType::Directory);
        assert_eq!(header.mode().unwrap(), 0o777);
        assert_eq!((header.uid().unwrap(), header.gid().unwrap()), (0, 0));
        assert_eq!(header.mtime().unwrap(), 1234);
        assert_eq!(header.size().unwrap(), 0);
        assert!(entries.next().is_none());
    }

    /// End-to-end verification against a real containerd artifact.
    ///
    /// Set `KATA_TEST_EROFS_TAR` to a decompressed layer tar, `KATA_TEST_EROFS_DIGEST`
    /// to that layer's digest from the image manifest and `KATA_TEST_EROFS_ROOTHASH` to the
    /// `roothash` containerd wrote into the `.dmverity` sidecar for the same layer.
    /// The test then proves that genpolicy, on its own, arrives at the hash the
    /// host will present at runtime. Skipped when the variables are unset because
    /// it needs a live erofs-utils and a real image.
    #[test]
    fn layer_root_hash_matches_containerd_sidecar() {
        let (tar, digest, expected) = match (
            std::env::var("KATA_TEST_EROFS_TAR"),
            std::env::var("KATA_TEST_EROFS_DIGEST"),
            std::env::var("KATA_TEST_EROFS_ROOTHASH"),
        ) {
            (Ok(t), Ok(d), Ok(h)) => (t, d, h),
            _ => return,
        };
        let output = Command::new("mkfs.erofs").arg("-V").output().unwrap();
        let mkfs = Mkfs {
            version: parse_version(&String::from_utf8_lossy(&output.stdout))
                .unwrap()
                .to_string(),
            options: kata_deploy_options(),
        };
        let (hash, _) = layer_root_hash(Path::new(&tar), &digest, &mkfs).unwrap();
        assert_eq!(hash, expected);
    }
}
