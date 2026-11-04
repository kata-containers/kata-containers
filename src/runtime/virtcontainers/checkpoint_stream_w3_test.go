// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"io"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/mock"
	"github.com/stretchr/testify/require"
)

func TestCheckpointStreamReopensClosedGeneration(t *testing.T) {
	for _, stream := range []string{"stdout", "stderr"} {
		t.Run(stream, func(t *testing.T) {
			url, err := mock.GenerateKataMockHybridVSock()
			require.NoError(t, err)
			defer mock.RemoveKataMockHybridVSock(url)
			server := &mock.HybridVSockTTRPCMock{}
			require.NoError(t, server.Start(url))
			defer server.Stop()
			k := &kataAgent{ctx: context.Background(), keepConn: true, state: KataAgentState{URL: url}}
			require.NoError(t, k.connect(context.Background()))
			defer k.disconnect(context.Background())
			read := k.readProcessStdout
			if stream == "stderr" {
				read = k.readProcessStderr
			}
			for generation := 0; generation < 3; generation++ {
				require.NoError(t, k.client.Close())
				_, err := read(context.Background(), &Container{id: "workload"}, "init", make([]byte, 16))
				require.ErrorIs(t, err, io.EOF, "a transport reset must reconnect before returning the guest's real EOF")
			}
		})
	}
}

func TestCheckpointCanceledStreamDoesNotReconnect(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	k := &kataAgent{ctx: context.Background(), keepConn: true}
	_, err := k.readProcessStdout(ctx, &Container{id: "workload"}, "init", make([]byte, 16))
	require.ErrorIs(t, err, context.Canceled)
}
