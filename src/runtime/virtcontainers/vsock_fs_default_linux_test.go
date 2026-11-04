// Copyright (c) 2026 BoCloud
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"os"
	"path/filepath"
	"testing"
)

func TestVsockFSDefaultDirectorySharing(t *testing.T) {
	root := t.TempDir()
	kubelet := filepath.Join(root, "kubelet")
	business := filepath.Join(root, "data", "18", "skill")
	anonymous := filepath.Join(root, "containerd", "volumes", "anonymous")
	sibling := kubelet + "-other"
	for _, path := range []string{kubelet, business, anonymous, sibling} {
		if err := os.MkdirAll(path, 0700); err != nil {
			t.Fatal(err)
		}
	}
	for _, kind := range []string{"secret", "configmap", "projected", "downward-api", "empty-dir"} {
		if err := os.MkdirAll(filepath.Join(kubelet, "pods", "pod", "volumes", "kubernetes.io~"+kind), 0700); err != nil {
			t.Fatal(err)
		}
	}
	file := filepath.Join(business, "file")
	if err := os.WriteFile(file, []byte("content"), 0600); err != nil {
		t.Fatal(err)
	}
	aliases := map[string]string{
		filepath.Join(root, "root-alias"):         kubelet,
		filepath.Join(root, "root-chain"):         "root-alias",
		filepath.Join(root, "into-kubelet"):       kubelet,
		filepath.Join(kubelet, "out-to-business"): business,
		filepath.Join(root, "business-alias"):     business,
		filepath.Join(root, "broken"):             filepath.Join(root, "absent"),
	}
	for link, target := range aliases {
		if err := os.Symlink(target, link); err != nil {
			t.Fatal(err)
		}
	}
	badUTF8 := filepath.Join(root, "bad-"+string([]byte{0xff}))
	badComma := filepath.Join(root, "bad,export")
	badNewline := filepath.Join(root, "bad\nexport")
	badCR := filepath.Join(root, "bad\rexport")
	for _, path := range []string{badUTF8, badComma, badNewline, badCR} {
		if err := os.Mkdir(path, 0700); err != nil {
			t.Fatal(err)
		}
	}
	original := defaultKubernetesRootDir
	defaultKubernetesRootDir = kubelet
	t.Cleanup(func() { defaultKubernetesRootDir = original })

	for _, tc := range []struct {
		name, source, kubeletRoot string
		wantSource                string
		wantError                 bool
	}{
		{"project without allowlist", business, kubelet, business, false},
		{"anonymous directory", anonymous, kubelet, anonymous, false},
		{"root boundary sibling", sibling, kubelet, sibling, false},
		{"root itself", kubelet, kubelet, "", false},
		{"default root", kubelet, "", "", false},
		{"secret", filepath.Join(kubelet, "pods/pod/volumes/kubernetes.io~secret"), kubelet, "", false},
		{"configmap", filepath.Join(kubelet, "pods/pod/volumes/kubernetes.io~configmap"), kubelet, "", false},
		{"projected", filepath.Join(kubelet, "pods/pod/volumes/kubernetes.io~projected"), kubelet, "", false},
		{"downward api", filepath.Join(kubelet, "pods/pod/volumes/kubernetes.io~downward-api"), kubelet, "", false},
		{"empty dir", filepath.Join(kubelet, "pods/pod/volumes/kubernetes.io~empty-dir"), kubelet, "", false},
		{"source into root", filepath.Join(root, "into-kubelet"), kubelet, "", false},
		{"source out of root", filepath.Join(kubelet, "out-to-business"), kubelet, "", false},
		{"root symlink chain", kubelet, filepath.Join(root, "root-chain"), "", false},
		{"canonical root source out", filepath.Join(kubelet, "out-to-business"), filepath.Join(root, "root-chain"), "", false},
		{"lexical root alias", filepath.Join(root, "root-chain/out-to-business"), filepath.Join(root, "root-chain"), "", false},
		{"business symlink", filepath.Join(root, "business-alias"), kubelet, business, false},
		{"missing kubelet root", business, filepath.Join(root, "absent-root"), business, false},
		{"single file", file, kubelet, "", false},
		{"relative source", "relative", kubelet, "", false},
		{"missing source", filepath.Join(root, "absent"), kubelet, "", true},
		{"broken symlink", filepath.Join(root, "broken"), kubelet, "", true},
		{"invalid UTF8 export root", badUTF8, kubelet, "", true},
		{"comma export root", badComma, kubelet, "", true},
		{"newline export root", badNewline, kubelet, "", true},
		{"carriage return export root", badCR, kubelet, "", true},
		{"NUL export root", filepath.Join(root, "bad\x00export"), kubelet, "", true},
		{"relative kubelet root", business, "relative-root", "", true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			vm, err := os.MkdirTemp("", "v-")
			if err != nil {
				t.Fatal(err)
			}
			defer os.RemoveAll(vm)
			f, err := NewFilesystemShare(&Sandbox{config: &SandboxConfig{
				KubeletRootDir:   tc.kubeletRoot,
				HypervisorType:   FirecrackerHypervisor,
				HypervisorConfig: HypervisorConfig{VsockFSDaemon: "/bin/cat"},
			}, hypervisor: &firecracker{vmPath: vm, hybridSocketPath: filepath.Join(vm, "v")}})
			if err != nil {
				t.Fatal(err)
			}
			defer f.watcher.Close()
			defer f.cleanupVsockFS(context.Background())
			shared, selected, err := f.shareVsockFS(context.Background(), &Container{id: "test"},
				&Mount{Source: tc.source, Destination: "/data"}, "volume")
			if tc.wantError {
				if err == nil || !selected {
					t.Fatalf("invalid source fell back instead of failing: selected=%v err=%v", selected, err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			if tc.wantSource == "" {
				if selected || shared != nil {
					t.Fatalf("excluded source selected: %+v %v", shared, selected)
				}
				return
			}
			if !selected || shared == nil || len(shared.volumeStorages) != 1 {
				t.Fatalf("directory not shared by default: selected=%v shared=%+v", selected, shared)
			}
			storage := shared.volumeStorages[0]
			if storage.Driver != "9p-vsock" || storage.Source != tc.wantSource {
				t.Fatalf("unexpected export: %+v", storage)
			}
		})
	}
}

func TestVsockFSKubeletSymlinkChainWatchRoot(t *testing.T) {
	root := t.TempDir()
	kubelet := filepath.Join(root, "kubelet")
	if err := os.Mkdir(kubelet, 0700); err != nil {
		t.Fatal(err)
	}
	alias := filepath.Join(root, "alias")
	chain := filepath.Join(root, "chain")
	if err := os.Symlink(kubelet, alias); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("alias", chain); err != nil {
		t.Fatal(err)
	}
	f, err := NewFilesystemShare(&Sandbox{config: &SandboxConfig{KubeletRootDir: chain}})
	if err != nil {
		t.Fatal(err)
	}
	defer f.watcher.Close()
	volume := filepath.Join(kubelet, "pods/00000000-0000-0000-0000-000000000000/volumes/kubernetes.io~secret/test")
	if !f.configVolRegex.MatchString(volume) || !f.timestampDirRegex.MatchString(filepath.Join(volume, "..2026_10_29_10_00_00.123456")) {
		t.Fatal("canonical kubelet path no longer matches system-volume watching")
	}
}

func TestVsockFSDefaultSharingDisabledModes(t *testing.T) {
	for _, tc := range []struct {
		name string
		s    *Sandbox
	}{
		{"nil config", &Sandbox{hypervisor: &firecracker{}}},
		{"no daemon", &Sandbox{config: &SandboxConfig{}, hypervisor: &firecracker{}}},
		{"non Firecracker", &Sandbox{config: &SandboxConfig{HypervisorConfig: HypervisorConfig{VsockFSDaemon: "/bin/cat"}}, hypervisor: &mockHypervisor{}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f, err := NewFilesystemShare(tc.s)
			if err != nil {
				t.Fatal(err)
			}
			defer f.watcher.Close()
			shared, selected, err := f.shareVsockFS(context.Background(), &Container{id: "test"}, &Mount{Source: t.TempDir()}, "volume")
			if err != nil || selected || shared != nil {
				t.Fatalf("disabled mode selected export: %+v %v %v", shared, selected, err)
			}
		})
	}
}
