// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use oci_client::{
    client::{linux_amd64_resolver, ClientConfig},
    secrets::RegistryAuth,
    Client, Reference,
};
use tokio::io::AsyncWriteExt;

/// An eStargz layer is a series of gzip members, one per file chunk, so a decoder that stops
/// after the first member yields a truncated tar. Each layer must decompress to its diff_id.
#[tokio::test]
async fn estargz_layers_decompress_to_their_diff_ids() {
    let reference: Reference = "ghcr.io/stargz-containers/alpine:3.15.3-esgz"
        .parse()
        .unwrap();
    let client = Client::new(ClientConfig {
        platform_resolver: Some(Box::new(linux_amd64_resolver)),
        ..Default::default()
    });
    let (manifest, _, config) = client
        .pull_manifest_and_config(&reference, &RegistryAuth::Anonymous)
        .await
        .unwrap();
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    let diff_ids = config["rootfs"]["diff_ids"].as_array().unwrap();
    assert_eq!(manifest.layers.len(), diff_ids.len());

    let dir = tempfile::tempdir().unwrap();
    let compressed = dir.path().join("layer.tar.gz");
    let decompressed = dir.path().join("layer.tar");
    for (layer, diff_id) in manifest.layers.iter().zip(diff_ids) {
        let mut file = tokio::fs::File::create(&compressed).await.unwrap();
        client
            .pull_blob(&reference, layer.digest.as_str(), &mut file)
            .await
            .unwrap();
        file.flush().await.unwrap();

        genpolicy::registry::decompress_layer(&compressed, &decompressed).unwrap();

        let digest = openssl::sha::sha256(&std::fs::read(&decompressed).unwrap());
        let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            format!("sha256:{digest}"),
            diff_id.as_str().unwrap(),
            "layer {} did not decompress completely",
            layer.digest
        );
    }
}
