// SPDX-License-Identifier: Apache-2.0

package containerdshim

import (
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"syscall"
	"testing"
	"time"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	"github.com/containerd/containerd/api/types/task"
	deviceconfig "github.com/kata-containers/kata-containers/src/runtime/pkg/device/config"
	ktu "github.com/kata-containers/kata-containers/src/runtime/pkg/katatestutils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils/katatrace"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/vcmock"
	"github.com/stretchr/testify/require"
)

// These tests catch create() leaving the NEW host task ID as the init ExecId
// although the VM checkpoint contains OLD guest container/init identities.
// Only the VMM/guest boundary is replaced; create, start, wait and Kill are real.
func standaloneRestoreFixture(t *testing.T) (*service, *container, *standaloneTestSandbox) {
	t.Helper()
	checkpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(`{"id":"old-guest-container"}`), 0o600))
	sandbox := &standaloneTestSandbox{Sandbox: &vcmock.Sandbox{MockID: "new-host-container", MockContainers: []*vcmock.Container{{MockID: "new-host-container"}}}}
	katatrace.SetTracing(false)
	previousCreate := testingImpl.CreateSandboxFunc
	previousManagement := defaultStartManagementServerFunc
	t.Cleanup(func() {
		testingImpl.CreateSandboxFunc = previousCreate
		defaultStartManagementServerFunc = previousManagement
	})
	testingImpl.CreateSandboxFunc = func(_ context.Context, cfg vc.SandboxConfig, _ func(context.Context) error) (vc.VCSandbox, error) {
		require.NotNil(t, cfg.RestoreConfig)
		require.Equal(t, "old-guest-container", cfg.RestoreConfig.PendingWorkloadGuestID)
		require.False(t, cfg.RestoreConfig.DeferWorkloadAdoption)
		return sandbox, nil
	}
	defaultStartManagementServerFunc = nil
	tmp, bundle, configPath := ktu.SetupOCIConfigFile(t)
	runtimeConfig, err := newTestRuntimeConfig(tmp, true)
	require.NoError(t, err)
	runtimeConfig.DisableNewNetNs = true // Unit test creates no network namespace.
	runtimeConfig.HypervisorConfig.ColdPlugVFIO = deviceconfig.NoPort
	spec, err := compatoci.ParseConfigJSON(bundle)
	require.NoError(t, err)
	spec.Annotations = map[string]string{restoreIntentAnnotation: "true"}
	require.NoError(t, ktu.WriteOCIConfigFile(spec, configPath))
	ctx := context.Background()
	s := &service{id: "new-host-container", ctx: ctx, rootCtx: ctx, config: &runtimeConfig, containers: make(map[string]*container), ec: make(chan exit, 4)}
	c, err := create(ctx, s, &taskAPI.CreateTaskRequest{ID: "new-host-container", Bundle: bundle, Checkpoint: checkpoint})
	require.NoError(t, err)
	require.Equal(t, vc.SingleContainer, c.cType)
	require.True(t, c.restored)
	s.containers[c.id] = c
	return s, c, sandbox
}

type standaloneTestSandbox struct {
	*vcmock.Sandbox
	IOStreamFunc    func(string, string) (io.WriteCloser, io.Reader, io.Reader, error)
	WaitProcessFunc func(string, string) (int32, error)
}

func (s *standaloneTestSandbox) IOStream(cid, pid string) (io.WriteCloser, io.Reader, io.Reader, error) {
	return s.IOStreamFunc(cid, pid)
}

func (s *standaloneTestSandbox) WaitProcess(_ context.Context, cid, pid string) (int32, error) {
	return s.WaitProcessFunc(cid, pid)
}

func (s *standaloneTestSandbox) GetOOMEvent(context.Context) (string, error) {
	return "", errors.New("Dead agent") // End the unit-test watcher without any agent RPC.
}

func TestStandaloneRestoreInitIdentity(t *testing.T) {
	_, c, _ := standaloneRestoreFixture(t)
	require.Equal(t, "new-host-container", c.id)
	require.Equal(t, "old-guest-container", c.initProcessID())
}

func TestStandaloneRestoreInitIOAndWait(t *testing.T) {
	s, c, sandbox := standaloneRestoreFixture(t)
	ioIDs := make(chan [2]string, 1)
	waitIDs := make(chan [2]string, 1)
	release := make(chan struct{})
	sandbox.IOStreamFunc = func(cid, pid string) (io.WriteCloser, io.Reader, io.Reader, error) {
		ioIDs <- [2]string{cid, pid}
		return nil, nil, nil, nil
	}
	sandbox.WaitProcessFunc = func(cid, pid string) (int32, error) {
		waitIDs <- [2]string{cid, pid}
		<-release
		return 0, nil
	}
	require.NoError(t, startContainer(context.Background(), s, c))
	gotIO := <-ioIDs
	var gotWait [2]string
	select {
	case gotWait = <-waitIDs:
	case <-time.After(time.Second):
		close(release)
		t.Fatal("restored init wait not reached")
	}
	close(release)
	select {
	case <-s.ec:
	case <-time.After(time.Second):
		t.Fatal("restored init exit not published")
	}
	s.teardownWg.Wait()
	require.Equal(t, [2]string{"new-host-container", "old-guest-container"}, gotIO)
	require.Equal(t, [2]string{"new-host-container", "old-guest-container"}, gotWait)
}

type standaloneSignalSandbox struct {
	vc.VCSandbox
	calls [][2]string
}

func (s *standaloneSignalSandbox) SignalProcess(_ context.Context, cid, pid string, _ syscall.Signal, _ bool) error {
	s.calls = append(s.calls, [2]string{cid, pid})
	return nil
}

func TestStandaloneRestoreInitKillKeepsNewExecIdentity(t *testing.T) {
	s, c, sandbox := standaloneRestoreFixture(t)
	signalSandbox := &standaloneSignalSandbox{VCSandbox: sandbox}
	s.sandbox = signalSandbox
	c.status = task.Status_RUNNING
	c.execs["new-exec"] = &exec{id: "new-guest-exec", status: task.Status_RUNNING}
	_, err := s.Kill(context.Background(), &taskAPI.KillRequest{ID: c.id, Signal: uint32(syscall.SIGTERM)})
	require.NoError(t, err)
	_, err = s.Kill(context.Background(), &taskAPI.KillRequest{ID: c.id, ExecID: "new-exec", Signal: uint32(syscall.SIGTERM)})
	require.NoError(t, err)
	require.Equal(t, [][2]string{{"new-host-container", "old-guest-container"}, {"new-host-container", "new-guest-exec"}}, signalSandbox.calls)
}

func TestStandaloneRestoreExecWaitKeepsNewExecIdentity(t *testing.T) {
	s, c, sandbox := standaloneRestoreFixture(t)
	e := &exec{id: "new-guest-exec", exitIOch: make(chan struct{}), exitCh: make(chan uint32, 1)}
	c.execs["new-exec"] = e
	close(e.exitIOch)
	var got [2]string
	sandbox.WaitProcessFunc = func(cid, pid string) (int32, error) {
		got = [2]string{cid, pid}
		return 17, nil
	}
	ret, err := wait(context.Background(), s, c, "new-exec")
	require.NoError(t, err)
	require.Equal(t, int32(17), ret)
	require.Equal(t, [2]string{"new-host-container", "new-guest-exec"}, got)
	select {
	case <-s.ec:
	case <-time.After(time.Second):
		t.Fatal("new exec exit not published")
	}
}
