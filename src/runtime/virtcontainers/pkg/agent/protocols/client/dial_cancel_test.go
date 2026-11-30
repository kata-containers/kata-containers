// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package client

import (
	"bufio"
	"context"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
)

func TestAgentDialCancelClosesHybridHandshake(t *testing.T) {
	dir, err := os.MkdirTemp("", "hvsock-cancel-")
	require.NoError(t, err)
	defer os.RemoveAll(dir)
	path := filepath.Join(dir, "agent.sock")
	listener, err := net.Listen("unix", path)
	require.NoError(t, err)
	defer listener.Close()
	require.NoError(t, listener.(*net.UnixListener).SetDeadline(time.Now().Add(3*time.Second)))

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	result := make(chan error, 1)
	go func() {
		client, err := NewAgentClient(ctx, "hvsock://"+path+":1024", 3)
		if client != nil {
			client.Close()
		}
		result <- err
	}()
	peer, err := listener.Accept()
	require.NoError(t, err)
	defer peer.Close()
	require.NoError(t, peer.SetReadDeadline(time.Now().Add(time.Second)))
	line, err := bufio.NewReader(peer).ReadString('\n')
	require.NoError(t, err)
	require.Equal(t, "CONNECT 1024\n", line)
	cancel()
	select {
	case err := <-result:
		require.ErrorIs(t, err, context.Canceled)
	case <-time.After(time.Second):
		t.Fatal("dial did not return after cancellation during handshake")
	}
	require.NoError(t, peer.SetReadDeadline(time.Now().Add(time.Second)))
	n, err := peer.Read(make([]byte, 1))
	require.Zero(t, n)
	require.ErrorContains(t, err, "EOF", "canceled dial must close the peer")
}
