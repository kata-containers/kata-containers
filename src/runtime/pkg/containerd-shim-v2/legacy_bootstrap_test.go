// Copyright (c) 2026 IBM Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"net"
	"path/filepath"
	"strings"
	"testing"
	"time"

	bootapi "github.com/containerd/containerd/api/runtime/bootstrap/v1"
	cdshim "github.com/containerd/containerd/v2/pkg/shim"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestLegacyBootstrapAddress(t *testing.T) {
	const addr = "unix:///run/containerd/s/abc123"

	tests := []struct {
		name              string
		containerdVersion string
		wantLegacy        bool
	}{
		{name: "empty ContainerdVersion triggers legacy path", wantLegacy: true},
		{name: "non-empty ContainerdVersion skips legacy path", containerdVersion: "v2.3.6"},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			params := &bootapi.BootstrapParams{ContainerdVersion: tc.containerdVersion}

			data, legacy := legacyBootstrapAddress(params, addr)

			assert.Equal(t, tc.wantLegacy, legacy)
			if !legacy {
				assert.Nil(t, data)
				return
			}
			assert.Equal(t, addr, string(data))
		})
	}
}

func TestLegacyBootstrapAddressIsDialable(t *testing.T) {
	socketPath := filepath.Join(t.TempDir(), "shim.sock")
	listener, err := net.Listen("unix", socketPath)
	require.NoError(t, err)
	defer listener.Close()

	address := "unix://" + socketPath
	data, legacy := legacyBootstrapAddress(&bootapi.BootstrapParams{}, address)
	require.True(t, legacy)

	conn, err := cdshim.Connect(string(data), func(address string, timeout time.Duration) (net.Conn, error) {
		return net.DialTimeout("unix", strings.TrimPrefix(address, "unix://"), timeout)
	})
	require.NoError(t, err)
	require.NoError(t, conn.Close())
}

func TestResolveBootstrapIdentity(t *testing.T) {
	const (
		realID      = "8952869dadb308111fe76899600e21df106489b9847c93d310fe7385a490d6a4"
		realAddress = "unix:///run/containerd/containerd.sock"
		typeURL     = "runtimeoptions.v1.Options"
	)

	tests := []struct {
		name        string
		params      *bootapi.BootstrapParams
		idFlag      string
		addressFlag string
		wantID      string
		wantAddress string
	}{
		{
			name: "modern containerd params are trusted",
			params: &bootapi.BootstrapParams{
				InstanceID:            realID,
				ContainerdVersion:     "v2.3.6",
				ContainerdGrpcAddress: realAddress,
			},
			idFlag:      "ignored-id",
			addressFlag: "ignored-address",
			wantID:      realID,
			wantAddress: realAddress,
		},
		{
			// containerd <= 2.2 and the 2.3.0 pre-releases write the
			// task/runtime options types.Any to stdin. proto.Unmarshal
			// accepts it as a BootstrapParams, leaving InstanceID set to
			// the options type URL and the gRPC address empty.
			name: "types.Any misparsed as params falls back to flags",
			params: &bootapi.BootstrapParams{
				InstanceID: typeURL,
			},
			idFlag:      realID,
			addressFlag: realAddress,
			wantID:      realID,
			wantAddress: realAddress,
		},
		{
			// CRI-O sends no stdin, so the SDK's deprecated-fields
			// fallback has already populated the params from the flags
			// and the GRPC_ADDRESS environment variable.
			name: "CRI-O deprecated fallback params are kept",
			params: &bootapi.BootstrapParams{
				InstanceID:            realID,
				ContainerdGrpcAddress: realAddress,
			},
			wantID:      realID,
			wantAddress: realAddress,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			id, address := resolveBootstrapIdentity(tc.params, tc.idFlag, tc.addressFlag)
			assert.Equal(t, tc.wantID, id)
			assert.Equal(t, tc.wantAddress, address)
		})
	}
}
