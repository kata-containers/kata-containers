// Copyright (c) 2022 Boston University
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::args::{DirectVolSubcommand, DirectVolumeCommand};

use anyhow::{anyhow, Context, Ok, Result};
use http_body_util::BodyExt;
use hyper::StatusCode;
use kata_types::mount::{
    get_volume_mount_info, join_path, DirectVolumeMountInfo, KATA_DIRECT_VOLUME_ROOT_PATH,
    KATA_MOUNT_INFO_FILE_NAME,
};
use nix;
use std::fs;
use url;

use agent::ResizeVolumeRequest;
use shim_interface::shim_mgmt::client::MgmtClient;
use shim_interface::shim_mgmt::{
    DIRECT_VOLUME_PATH_KEY, DIRECT_VOLUME_RESIZE_URL, DIRECT_VOLUME_STATS_URL,
};

use crate::utils::TIMEOUT;

const CONTENT_TYPE_JSON: &str = "application/json";

fn run_async<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

pub fn handle_direct_volume(vol_cmd: DirectVolumeCommand) -> Result<()> {
    if !nix::unistd::Uid::effective().is_root() {
        return Err(anyhow!(
            "super-user privileges are required for the direct-volume subcommand"
        ));
    }
    let command = vol_cmd.directvol_cmd;
    let cmd_result: Option<String> = match command {
        DirectVolSubcommand::Add(args) => add(&args.volume_path, &args.mount_info)?,
        DirectVolSubcommand::Remove(args) => remove(&args.volume_path)?,
        DirectVolSubcommand::Stats(args) => {
            run_async(stats(&args.volume_path, args.sandbox_id.as_deref()))?
        }
        DirectVolSubcommand::Resize(args) => run_async(resize(
            &args.volume_path,
            args.resize_size,
            args.sandbox_id.as_deref(),
        ))?,
    };
    if let Some(cmd_result) = cmd_result {
        println!("{cmd_result}");
    }

    Ok(())
}

fn resolve_sandbox_id(volume_path: &str, sandbox_id: Option<&str>) -> Result<String> {
    match sandbox_id {
        Some(id) => Ok(id.to_owned()),
        None => get_sandbox_id_for_volume(volume_path),
    }
}

async fn resize(volume_path: &str, size: u64, sandbox_id: Option<&str>) -> Result<Option<String>> {
    let sandbox_id = resolve_sandbox_id(volume_path, sandbox_id)?;
    let mount_info = get_volume_mount_info(volume_path)?;
    let resize_req = ResizeVolumeRequest {
        size,
        volume_guest_path: mount_info.device,
    };
    let encoded = serde_json::to_string(&resize_req)?;
    let shim_client = MgmtClient::new(&sandbox_id, Some(TIMEOUT))?;

    let url = DIRECT_VOLUME_RESIZE_URL;
    let response = shim_client
        .post(url, &String::from(CONTENT_TYPE_JSON), &encoded)
        .await?;
    let status = response.status();
    if status != StatusCode::OK {
        let body = format!("{:?}", response.into_body());
        return Err(anyhow!(
            "failed to resize volume ({:?}): {:?}",
            status,
            body
        ));
    }

    Ok(None)
}

async fn stats(volume_path: &str, sandbox_id: Option<&str>) -> Result<Option<String>> {
    let sandbox_id = resolve_sandbox_id(volume_path, sandbox_id)?;
    let mount_info = get_volume_mount_info(volume_path)?;

    let req_url = stats_url(&mount_info.device);
    let shim_client = MgmtClient::new(&sandbox_id, Some(TIMEOUT))?;
    let response = shim_client.get(&req_url).await?;
    Ok(Some(read_stats_response(response).await?))
}

fn stats_url(device: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(DIRECT_VOLUME_PATH_KEY, device)
        .finish();
    format!("{DIRECT_VOLUME_STATS_URL}?{query}")
}

async fn read_stats_response<B>(response: hyper::Response<B>) -> Result<String>
where
    B: hyper::body::Body,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .context("failed to read volume stats response")?
        .to_bytes();
    let body = String::from_utf8(bytes.to_vec()).context("volume stats response is not UTF-8")?;
    if !status.is_success() {
        return Err(anyhow!("failed to get volume stats ({status}): {body}"));
    }
    Ok(body)
}

// add writes the mount info (json string) of a direct volume into a filesystem path known to Kata Containers.
pub fn add(volume_path: &str, mount_info: &str) -> Result<Option<String>> {
    fs::create_dir_all(KATA_DIRECT_VOLUME_ROOT_PATH)?;
    let mount_info_dir_path = join_path(KATA_DIRECT_VOLUME_ROOT_PATH, volume_path)?;

    // create directory if missing
    fs::create_dir_all(&mount_info_dir_path)?;

    // This behavior of deserializing and serializing comes from
    // https://github.com/kata-containers/kata-containers/blob/cd27ad144e1a111cb606015c5c9671431535e644/src/runtime/pkg/direct-volume/utils.go#L57-L79
    // Assuming that this is for the purpose of validating the json schema.
    let unserialized_mount_info: DirectVolumeMountInfo = serde_json::from_str(mount_info)?;

    let mount_info_file_path = mount_info_dir_path.join(KATA_MOUNT_INFO_FILE_NAME);
    let serialized_mount_info = serde_json::to_string(&unserialized_mount_info)?;
    fs::write(mount_info_file_path, serialized_mount_info)?;

    Ok(None)
}

// remove deletes the direct volume path including all the files inside it.
pub fn remove(volume_path: &str) -> Result<Option<String>> {
    let path = join_path(KATA_DIRECT_VOLUME_ROOT_PATH, volume_path)?;
    // removes path and any children it contains.
    fs::remove_dir_all(path)?;

    Ok(None)
}

// get_sandbox_id_for_volume finds the id of the first sandbox found in the dir.
// We expect a direct-assigned volume is associated with only a sandbox at a time.
pub fn get_sandbox_id_for_volume(volume_path: &str) -> Result<String> {
    let dir_path = join_path(KATA_DIRECT_VOLUME_ROOT_PATH, volume_path)?;
    let paths = fs::read_dir(dir_path)?;
    for path in paths {
        let path = path?;
        // compare with MOUNT_INFO_FILE_NAME
        if path.file_name() == KATA_MOUNT_INFO_FILE_NAME {
            continue;
        }

        let file_name = path.file_name();
        // turn file_name into String and return it
        let file_name = file_name.to_str().ok_or_else(|| {
            anyhow!(
                "failed to convert file_name {:?} to string",
                file_name.to_string_lossy()
            )
        })?;

        return Ok(String::from(file_name));
    }

    Err(anyhow!("no sandbox found for {}", volume_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Commands, KataCtlCli};
    use anyhow::anyhow;
    use clap::Parser;
    use kata_types::mount::DirectVolumeMountInfo;
    use rstest::{fixture, rstest};
    use serial_test::serial;
    use std::{collections::HashMap, fs};
    use tempfile::{tempdir, TempDir};
    use test_utils::skip_if_not_root;

    #[tokio::test]
    async fn test_stats_response() {
        use bytes::Bytes;
        use http_body_util::Full;

        let body = r#"{"usage":[],"volume_condition":{"abnormal":false}}"#;
        let response = hyper::Response::new(Full::new(Bytes::from(body)));
        assert_eq!(read_stats_response(response).await.unwrap(), body);

        let response = hyper::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Full::new(Bytes::from("volume not found")))
            .unwrap();
        let error = read_stats_response(response).await.unwrap_err().to_string();
        assert!(error.contains("500 Internal Server Error"));
        assert!(error.contains("volume not found"));
    }

    #[rstest]
    #[case::stats_explicit(
        &["kata-ctl", "direct-volume", "stats", "/volume", "--sandbox-id", "explicit_sandbox_id"],
        Some("explicit_sandbox_id")
    )]
    #[case::stats_discovery(&["kata-ctl", "direct-volume", "stats", "/volume"], None)]
    #[case::resize_explicit(
        &["kata-ctl", "direct-volume", "resize", "/volume", "1024", "--sandbox-id", "explicit_sandbox_id"],
        Some("explicit_sandbox_id")
    )]
    #[case::resize_discovery(&["kata-ctl", "direct-volume", "resize", "/volume", "1024"], None)]
    fn test_direct_volume_sandbox_id(#[case] argv: &[&str], #[case] expected: Option<&str>) {
        let cli = KataCtlCli::try_parse_from(argv).unwrap();
        let Some(Commands::DirectVolume(command)) = cli.command else {
            panic!("expected direct-volume command");
        };
        let actual = match command.directvol_cmd {
            DirectVolSubcommand::Stats(args) => args.sandbox_id,
            DirectVolSubcommand::Resize(args) => args.sandbox_id,
            _ => panic!("expected stats or resize"),
        };
        assert_eq!(actual.as_deref(), expected);
    }

    #[test]
    fn test_explicit_sandbox_id_skips_discovery() {
        // No volume metadata directory exists for this temporary path.
        let volume = tempdir().unwrap();
        assert_eq!(
            resolve_sandbox_id(volume.path().to_str().unwrap(), Some("explicit_sandbox_id"))
                .unwrap(),
            "explicit_sandbox_id"
        );
    }

    #[test]
    fn test_stats_url() {
        let device = "/tmp/image with +&?#%.img";
        let uri = stats_url(device);
        let url = url::Url::parse(&format!("http://localhost{uri}")).unwrap();
        assert_eq!(url.path(), DIRECT_VOLUME_STATS_URL);
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![("path".into(), device.into())]
        );
    }

    #[test]
    #[serial]
    fn test_get_sandbox_id_for_volume() {
        // this test has to run as root, so has to manually cleanup afterwards
        skip_if_not_root!();

        // create KATA_DIRECT_VOLUME_ROOT_PATH first as safe_path::scoped_join
        // requires prefix dir to exist
        fs::create_dir_all(KATA_DIRECT_VOLUME_ROOT_PATH)
            .expect("create kata direct volume root path failed");

        let test_sandbox_id = "sandboxid_test_file";
        let test_volume_path = String::from("a/b/c");
        let joined_volume_path =
            join_path(KATA_DIRECT_VOLUME_ROOT_PATH, &test_volume_path).unwrap();

        let test_file_dir = joined_volume_path.join(test_sandbox_id);
        fs::create_dir_all(&joined_volume_path).expect("failed to mkdir -p");
        fs::write(&test_file_dir, "teststring").expect("failed to write");

        // test that get_sandbox_id gets the correct sandboxid it sees
        let got = get_sandbox_id_for_volume(&test_volume_path).unwrap();
        assert!(got.eq(test_sandbox_id));
        assert_eq!(
            resolve_sandbox_id(&test_volume_path, None).unwrap(),
            test_sandbox_id
        );

        // test that get_sandbox_id returns error if no sandboxid found
        fs::remove_file(&test_file_dir).expect("failed to remove");
        get_sandbox_id_for_volume(&test_volume_path).expect_err("error expected");

        // cleanup test directory
        fs::remove_dir_all(&joined_volume_path).expect("failed to cleanup test")
    }

    #[fixture]
    fn root_fs() -> TempDir {
        tempdir().expect("failed to create tmpdir")
    }

    #[rstest]
    #[case::relative_secret_path("../../etc/passwd", "Li4vLi4vZXRjL3Bhc3N3ZA==")] // "Li4vLi4vZXRjL3Bhc3N3ZA==" is b64 encoded url of "../../etc/passwd"
    #[case::byte_array_path("abcdddd", "YWJjZGRkZA==")] // "YWJjZGRkZA==" is the b64 url encoded string of "abcdddd"
    fn test_path_join(
        root_fs: TempDir,
        #[case] volume_path: &str,
        #[case] expected_encoded_path: &str,
    ) {
        let root_str = root_fs.path().to_str().unwrap();

        let result = join_path(root_str, volume_path).expect("Should return Ok for valid paths");

        let expected = root_fs.path().join(expected_encoded_path);
        assert_eq!(result, expected);
    }

    #[rstest]
    fn test_path_join_empty_path_error(root_fs: TempDir) {
        let root_str = root_fs.path().to_str().unwrap();

        let result = join_path(root_str, "");

        let err = result.expect_err("Should fail for empty volume_path");
        assert_eq!(
            err.to_string(),
            anyhow!(std::io::ErrorKind::NotFound).to_string()
        );
    }

    #[test]
    #[serial]
    fn test_add_remove() {
        skip_if_not_root!();
        // example volume dir is a/b/c, note the behavior of join would take "/a" as absolute path.
        // testing with isn't really viable here since the path is then b64 encoded,
        // so this test had to run as root and call `remove()` to manully cleanup afterwards.

        fs::create_dir_all(KATA_DIRECT_VOLUME_ROOT_PATH)
            .expect("create kata direct volume root path failed");

        let base_dir = tempdir().expect("failed to create tmpdir");
        let dir_name = base_dir.path().join("a/b/c");
        let volume_path = String::from(dir_name.to_str().unwrap());
        let actual: DirectVolumeMountInfo = DirectVolumeMountInfo {
            volume_type: String::from("block"),
            device: String::from("/dev/sda"),
            fs_type: String::from("ext4"),
            metadata: HashMap::new(),
            options: vec![String::from("journal_dev"), String::from("noload")],
        };
        // serialize volumemountinfo into json string
        let mount_info = serde_json::to_string(&actual).unwrap();
        add(&volume_path, &mount_info).expect("add failed");
        let expected_file_path = volume_path;
        let expected: DirectVolumeMountInfo = get_volume_mount_info(&expected_file_path).unwrap();
        remove(&expected_file_path).expect("remove failed");
        assert_eq!(actual.device, expected.device);
        assert_eq!(actual.fs_type, expected.fs_type);
        assert_eq!(actual.metadata, expected.metadata);
        assert_eq!(actual.options, expected.options);
        assert_eq!(actual.volume_type, expected.volume_type);
    }
}
