// Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"context"
	"errors"
	"syscall"
	"testing"
	"time"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	"github.com/containerd/containerd/api/types/task"
	"github.com/containerd/containerd/v2/pkg/namespaces"
	"github.com/containerd/typeurl/v2"
	ktu "github.com/kata-containers/kata-containers/src/runtime/pkg/katatestutils"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/vcmock"
	specs "github.com/opencontainers/runtime-spec/specs-go"
)

func assertServiceMutexAvailable(t *testing.T, s *service) {
	t.Helper()

	acquired := make(chan struct{})
	go func() {
		s.mu.Lock()
		close(acquired)
		s.mu.Unlock()
	}()

	select {
	case <-acquired:
	case <-time.After(time.Second):
		t.Fatal("service mutex remained locked during sandbox teardown")
	}
}

func TestWaitDoesNotHoldServiceMutexDuringContainerTeardown(t *testing.T) {
	teardownStarted := make(chan struct{})
	releaseTeardown := make(chan struct{})

	sandbox := &vcmock.Sandbox{
		MockID: "sandbox",
		WaitProcessFunc: func(containerID, processID string) (int32, error) {
			return 0, nil
		},
		StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
			close(teardownStarted)
			<-releaseTeardown
			return &vcmock.Container{}, nil
		},
	}

	s, err := newTestService("sandbox")
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox

	exitIOch := make(chan struct{})
	close(exitIOch)
	c := &container{
		id:       "container",
		cType:    vc.PodContainer,
		status:   task.Status_RUNNING,
		exitIOch: exitIOch,
		exitCh:   make(chan uint32, 1),
	}
	s.containers[c.id] = c

	waitDone := make(chan error, 1)
	go func() {
		_, err := wait(context.Background(), s, c, "")
		waitDone <- err
	}()

	select {
	case <-teardownStarted:
	case <-time.After(time.Second):
		t.Fatal("container teardown did not start")
	}

	assertServiceMutexAvailable(t, s)
	close(releaseTeardown)

	select {
	case err := <-waitDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("wait did not finish after teardown was released")
	}
}

func TestWaitPublishesExitWithoutWaitingForOtherTeardown(t *testing.T) {
	teardownStarted := make(chan struct{})
	releaseTeardown := make(chan struct{})
	deleteContainerCalled := make(chan struct{})
	defer func() {
		select {
		case <-releaseTeardown:
		default:
			close(releaseTeardown)
		}
	}()

	sandbox := &vcmock.Sandbox{
		MockID: "sandbox",
		WaitProcessFunc: func(containerID, processID string) (int32, error) {
			return 0, nil
		},
		StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
			close(teardownStarted)
			<-releaseTeardown
			return &vcmock.Container{}, nil
		},
		DeleteContainerFunc: func(contID string) (vc.VCContainer, error) {
			close(deleteContainerCalled)
			return &vcmock.Container{}, nil
		},
	}

	s, err := newTestService("sandbox")
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox

	exitIOch := make(chan struct{})
	close(exitIOch)
	c := &container{
		id:       "container",
		cType:    vc.PodContainer,
		spec:     &specs.Spec{},
		status:   task.Status_RUNNING,
		exitIOch: exitIOch,
		exitCh:   make(chan uint32, 1),
	}
	s.containers[c.id] = c

	// Another container's cleanup holds teardownMu. This container's exit
	// must still be published; only its own cleanup has to wait.
	s.teardownMu.Lock()
	teardownLocked := true
	defer func() {
		if teardownLocked {
			s.teardownMu.Unlock()
		}
	}()

	waitDone := make(chan error, 1)
	go func() {
		_, err := wait(context.Background(), s, c, "")
		waitDone <- err
	}()

	select {
	case <-c.exitCh:
	case <-time.After(time.Second):
		t.Fatal("container exit waited for the teardown of another container")
	}

	select {
	case <-teardownStarted:
		t.Fatal("container teardown ran concurrently with another one")
	case <-time.After(100 * time.Millisecond):
	}

	// The exit is visible, but Delete must still wait until StopContainer
	// has finished, or it would delete a container that is being stopped.
	deleteDone := make(chan error, 1)
	go func() {
		_, err := s.Delete(context.Background(), &taskAPI.DeleteRequest{ID: c.id})
		deleteDone <- err
	}()

	s.teardownMu.Unlock()
	teardownLocked = false

	select {
	case <-teardownStarted:
	case <-time.After(time.Second):
		t.Fatal("container teardown did not start")
	}

	select {
	case <-deleteContainerCalled:
		t.Fatal("DeleteContainer ran before StopContainer completed")
	case <-time.After(100 * time.Millisecond):
	}

	close(releaseTeardown)

	select {
	case err := <-waitDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("wait did not finish after teardown was released")
	}

	select {
	case <-deleteContainerCalled:
	case <-time.After(time.Second):
		t.Fatal("DeleteContainer did not run after StopContainer completed")
	}

	select {
	case err := <-deleteDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("Delete did not finish")
	}
}

func TestRPCsDoNotEnterSandboxDuringTeardown(t *testing.T) {
	teardownStarted := make(chan struct{})
	releaseTeardown := make(chan struct{})
	entered := make(chan string, 2)

	sandbox := &vcmock.Sandbox{
		MockID: "sandbox",
		StopFunc: func(force bool) error {
			close(teardownStarted)
			<-releaseTeardown
			return nil
		},
		SignalProcessFunc: func(containerID, processID string, signal syscall.Signal, all bool) error {
			entered <- "SignalProcess"
			return nil
		},
		PauseContainerFunc: func(contID string) error {
			entered <- "PauseContainer"
			return nil
		},
	}

	s, err := newTestService("sandbox")
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox
	monitor := make(chan error, 1)
	s.monitor = monitor

	c := &container{
		id:     "container",
		cType:  vc.PodContainer,
		status: task.Status_RUNNING,
	}
	s.containers[c.id] = c

	watchDone := make(chan struct{})
	go func() {
		watchSandbox(context.Background(), s)
		close(watchDone)
	}()
	monitor <- errors.New("agent is dead")

	select {
	case <-teardownStarted:
	case <-time.After(time.Second):
		t.Fatal("sandbox teardown did not start")
	}

	// StopPodSandbox kills every container while the teardown runs; that
	// must succeed without reaching into the sandbox being torn down.
	if _, err := s.Kill(context.Background(), &taskAPI.KillRequest{ID: c.id, Signal: uint32(syscall.SIGKILL)}); err != nil {
		t.Fatalf("Kill failed during sandbox teardown: %v", err)
	}
	if _, err := s.Pause(context.Background(), &taskAPI.PauseRequest{ID: c.id}); err == nil {
		t.Fatal("Pause succeeded during sandbox teardown")
	}

	select {
	case call := <-entered:
		t.Fatalf("%s reached the sandbox during its teardown", call)
	default:
	}

	close(releaseTeardown)

	select {
	case <-watchDone:
	case <-time.After(time.Second):
		t.Fatal("sandbox watcher did not finish after teardown was released")
	}
}

func TestWatchSandboxDoesNotHoldServiceMutexDuringTeardown(t *testing.T) {
	teardownStarted := make(chan struct{})
	releaseTeardown := make(chan struct{})

	sandbox := &vcmock.Sandbox{
		MockID: "sandbox",
		StopFunc: func(force bool) error {
			close(teardownStarted)
			<-releaseTeardown
			return nil
		},
	}

	s, err := newTestService("sandbox")
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox
	monitor := make(chan error, 1)
	s.monitor = monitor

	watchDone := make(chan struct{})
	go func() {
		watchSandbox(context.Background(), s)
		close(watchDone)
	}()
	monitor <- errors.New("agent is dead")

	select {
	case <-teardownStarted:
	case <-time.After(time.Second):
		t.Fatal("sandbox teardown did not start")
	}

	assertServiceMutexAvailable(t, s)
	close(releaseTeardown)

	select {
	case <-watchDone:
	case <-time.After(time.Second):
		t.Fatal("sandbox watcher did not finish after teardown was released")
	}
}

func TestDeleteDoesNotActOnReplacedContainer(t *testing.T) {
	vcCalled := make(chan string, 2)

	sandbox := &vcmock.Sandbox{
		MockID: "sandbox",
		StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
			vcCalled <- "StopContainer"
			return &vcmock.Container{}, nil
		},
		DeleteContainerFunc: func(contID string) (vc.VCContainer, error) {
			vcCalled <- "DeleteContainer"
			return &vcmock.Container{}, nil
		},
	}

	s, err := newTestService("sandbox")
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox

	old := &container{
		id:     "container",
		cType:  vc.PodContainer,
		spec:   &specs.Spec{},
		status: task.Status_STOPPED,
	}
	s.containers[old.id] = old

	// Another teardown holds teardownMu, so Delete stops between its two
	// lookups: it has found and locked the old container, and waits here.
	s.teardownMu.Lock()
	teardownLocked := true
	defer func() {
		if teardownLocked {
			s.teardownMu.Unlock()
		}
	}()

	deleteDone := make(chan error, 1)
	go func() {
		_, err := s.Delete(context.Background(), &taskAPI.DeleteRequest{ID: old.id})
		deleteDone <- err
	}()

	// Nothing else takes the old container's lock, so failing to get it
	// means Delete holds it.
	deadline := time.Now().Add(time.Second)
	for old.teardownMu.TryLock() {
		old.teardownMu.Unlock()
		if time.Now().After(deadline) {
			t.Fatal("Delete did not lock the container it found")
		}
		time.Sleep(time.Millisecond)
	}

	// Meanwhile, the container is deleted and a new one is created with the
	// same ID.
	replacement := &container{
		id:     old.id,
		cType:  vc.PodContainer,
		spec:   &specs.Spec{},
		status: task.Status_CREATED,
	}
	s.mu.Lock()
	s.containers[old.id] = replacement
	s.mu.Unlock()
	s.teardownMu.Unlock()
	teardownLocked = false

	select {
	case err := <-deleteDone:
		if err == nil || !isNotFound(err) {
			t.Fatalf("Delete of a replaced container returned %v, want NotFound", err)
		}
	case <-time.After(time.Second):
		t.Fatal("Delete did not finish")
	}

	select {
	case call := <-vcCalled:
		t.Fatalf("Delete called %s on the replacement container", call)
	default:
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	if s.containers[old.id] != replacement {
		t.Fatal("Delete removed the replacement container")
	}
}

func TestCreateDoesNotRaceContainerTeardown(t *testing.T) {
	teardownStarted := make(chan struct{})
	releaseTeardown := make(chan struct{})
	createEntered := make(chan struct{}, 1)
	defer func() {
		select {
		case <-releaseTeardown:
		default:
			close(releaseTeardown)
		}
	}()

	// Simulate virtcontainers.Sandbox.containers: StopContainer -> Sandbox.Save
	// iterates the map while CreateContainer -> addContainer writes to it.
	sandboxContainers := map[string]struct{}{
		"init-container": {},
	}

	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		WaitProcessFunc: func(containerID, processID string) (int32, error) {
			return 0, nil
		},
		StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
			close(teardownStarted)
			<-releaseTeardown
			for range sandboxContainers {
			}
			return &vcmock.Container{}, nil
		},
		CreateContainerFunc: func(conf vc.ContainerConfig) (vc.VCContainer, error) {
			select {
			case createEntered <- struct{}{}:
			default:
			}
			sandboxContainers[conf.ID] = struct{}{}
			return &vcmock.Container{}, nil
		},
	}

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)
	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	if err != nil {
		t.Fatal(err)
	}

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	if err != nil {
		t.Fatal(err)
	}
	spec.Annotations = map[string]string{
		testContainerTypeAnnotation: testContainerTypeContainer,
		testSandboxIDAnnotation:     testSandboxID,
	}
	if err := ktu.WriteOCIConfigFile(spec, ociConfigFile); err != nil {
		t.Fatal(err)
	}

	s, err := newTestService(testSandboxID)
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox
	s.config = &runtimeConfig

	exitIOch := make(chan struct{})
	close(exitIOch)
	initCont := &container{
		id:       "init-container",
		cType:    vc.PodContainer,
		spec:     &specs.Spec{},
		status:   task.Status_RUNNING,
		exitIOch: exitIOch,
		exitCh:   make(chan uint32, 1),
	}
	s.containers[initCont.id] = initCont

	waitDone := make(chan error, 1)
	go func() {
		_, err := wait(context.Background(), s, initCont, "")
		waitDone <- err
	}()

	select {
	case <-teardownStarted:
	case <-time.After(time.Second):
		t.Fatal("init container teardown did not start")
	}

	// While wait() is tearing down the exited init container via
	// s.sandbox.StopContainer, containerd creates the next container in the
	// same pod sandbox. Create must not enter the non-thread-safe
	// virtcontainers.Sandbox concurrently with StopContainer.
	createStarted := make(chan struct{})
	createDone := make(chan error, 1)
	go func() {
		close(createStarted)
		ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
		_, err := s.Create(ctx, &taskAPI.CreateTaskRequest{
			ID:       testContainerID,
			Bundle:   bundlePath,
			Terminal: true,
		})
		createDone <- err
	}()
	<-createStarted

	select {
	case <-createEntered:
		close(releaseTeardown)
		<-waitDone
		<-createDone
		t.Fatal("CreateContainer ran concurrently with StopContainer during container teardown")
	case <-time.After(100 * time.Millisecond):
	}

	close(releaseTeardown)

	select {
	case err := <-waitDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("wait did not finish after teardown was released")
	}

	select {
	case err := <-createDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("Create did not finish after teardown was released")
	}
}

func TestCreateTimeoutHoldsTeardownLockUntilWorkerCompletes(t *testing.T) {
	createStarted := make(chan struct{})
	releaseCreate := make(chan struct{})
	stopEntered := make(chan struct{}, 1)
	defer func() {
		select {
		case <-releaseCreate:
		default:
			close(releaseCreate)
		}
	}()

	sandboxContainers := map[string]struct{}{
		"init-container": {},
	}

	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		WaitProcessFunc: func(containerID, processID string) (int32, error) {
			return 0, nil
		},
		CreateContainerFunc: func(conf vc.ContainerConfig) (vc.VCContainer, error) {
			close(createStarted)
			<-releaseCreate
			sandboxContainers[conf.ID] = struct{}{}
			return &vcmock.Container{}, nil
		},
		StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
			select {
			case stopEntered <- struct{}{}:
			default:
			}
			for range sandboxContainers {
			}
			return &vcmock.Container{}, nil
		},
	}

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)
	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	if err != nil {
		t.Fatal(err)
	}

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	if err != nil {
		t.Fatal(err)
	}
	spec.Annotations = map[string]string{
		testContainerTypeAnnotation: testContainerTypeContainer,
		testSandboxIDAnnotation:     testSandboxID,
	}
	if err := ktu.WriteOCIConfigFile(spec, ociConfigFile); err != nil {
		t.Fatal(err)
	}

	s, err := newTestService(testSandboxID)
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox
	s.config = &runtimeConfig

	exitIOch := make(chan struct{})
	close(exitIOch)
	initCont := &container{
		id:       "init-container",
		cType:    vc.PodContainer,
		spec:     &specs.Spec{},
		status:   task.Status_RUNNING,
		exitIOch: exitIOch,
		exitCh:   make(chan uint32, 1),
	}
	s.containers[initCont.id] = initCont

	createCtx, cancelCreate := context.WithCancel(namespaces.WithNamespace(context.Background(), "UnitTest"))
	defer cancelCreate()

	createDone := make(chan error, 1)
	go func() {
		_, err := s.Create(createCtx, &taskAPI.CreateTaskRequest{
			ID:       testContainerID,
			Bundle:   bundlePath,
			Terminal: true,
		})
		createDone <- err
	}()

	select {
	case <-createStarted:
	case <-time.After(time.Second):
		t.Fatal("create worker did not enter CreateContainer")
	}

	// Cancel the caller's request context while create() is still running.
	cancelCreate()

	select {
	case err := <-createDone:
		if err == nil {
			t.Fatal("expected Create to return a timeout error after context cancellation")
		}
	case <-time.After(time.Second):
		t.Fatal("Create did not return after context cancellation")
	}

	// s.mu must be released on timeout so management RPCs and sibling exit
	// publication stay responsive while the worker is still running.
	connectDone := make(chan error, 1)
	go func() {
		_, err := s.Connect(context.Background(), &taskAPI.ConnectRequest{ID: initCont.id})
		connectDone <- err
	}()
	select {
	case err := <-connectDone:
		if err != nil {
			t.Fatalf("Connect failed after Create timeout: %v", err)
		}
	case <-time.After(time.Second):
		t.Fatal("s.mu remained locked after Create timeout")
	}

	// teardownMu must remain held independently of s.mu until the create worker
	// completes.
	if s.teardownMu.TryLock() {
		s.teardownMu.Unlock()
		t.Fatal("teardownMu was released before create worker completed")
	}

	// A sibling container exiting now must be able to publish its exit status
	// under s.mu, but must still wait on teardownMu for the in-flight create
	// worker to finish before calling StopContainer.
	waitDone := make(chan error, 1)
	go func() {
		_, err := wait(context.Background(), s, initCont, "")
		waitDone <- err
	}()

	select {
	case <-initCont.exitCh:
	case <-time.After(time.Second):
		t.Fatal("sibling wait() did not publish exit status after Create timeout")
	}

	select {
	case <-stopEntered:
		close(releaseCreate)
		<-waitDone
		t.Fatal("StopContainer ran concurrently with in-flight create worker after Create timeout")
	case <-time.After(100 * time.Millisecond):
	}

	close(releaseCreate)

	select {
	case err := <-waitDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("wait did not finish after create worker completed")
	}

	select {
	case <-stopEntered:
	default:
		t.Fatal("StopContainer never ran after create worker completed")
	}
}

func TestCreateCanceledWhileWaitingForContainerTeardown(t *testing.T) {
	teardownStarted := make(chan struct{})
	releaseTeardown := make(chan struct{})
	createEntered := make(chan struct{}, 1)
	defer func() {
		select {
		case <-releaseTeardown:
		default:
			close(releaseTeardown)
		}
	}()

	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		WaitProcessFunc: func(containerID, processID string) (int32, error) {
			return 0, nil
		},
		StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
			close(teardownStarted)
			<-releaseTeardown
			return &vcmock.Container{}, nil
		},
		CreateContainerFunc: func(conf vc.ContainerConfig) (vc.VCContainer, error) {
			select {
			case createEntered <- struct{}{}:
			default:
			}
			return &vcmock.Container{}, nil
		},
	}

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)
	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	if err != nil {
		t.Fatal(err)
	}

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	if err != nil {
		t.Fatal(err)
	}
	spec.Annotations = map[string]string{
		testContainerTypeAnnotation: testContainerTypeContainer,
		testSandboxIDAnnotation:     testSandboxID,
	}
	if err := ktu.WriteOCIConfigFile(spec, ociConfigFile); err != nil {
		t.Fatal(err)
	}

	s, err := newTestService(testSandboxID)
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.sandbox = sandbox
	s.config = &runtimeConfig

	exitIOch := make(chan struct{})
	close(exitIOch)
	initCont := &container{
		id:       "init-container",
		cType:    vc.PodContainer,
		spec:     &specs.Spec{},
		status:   task.Status_RUNNING,
		exitIOch: exitIOch,
		exitCh:   make(chan uint32, 1),
	}
	s.containers[initCont.id] = initCont

	waitDone := make(chan error, 1)
	go func() {
		_, err := wait(context.Background(), s, initCont, "")
		waitDone <- err
	}()

	select {
	case <-teardownStarted:
	case <-time.After(time.Second):
		t.Fatal("init container teardown did not start")
	}

	createCtx, cancelCreate := context.WithCancel(namespaces.WithNamespace(context.Background(), "UnitTest"))
	defer cancelCreate()

	createStarted := make(chan struct{})
	createDone := make(chan error, 1)
	go func() {
		close(createStarted)
		_, err := s.Create(createCtx, &taskAPI.CreateTaskRequest{
			ID:       testContainerID,
			Bundle:   bundlePath,
			Terminal: true,
		})
		createDone <- err
	}()
	<-createStarted

	// Let Create enter the teardownMu wait, then cancel its request context
	// while teardown is still running.
	time.Sleep(50 * time.Millisecond)
	cancelCreate()

	select {
	case err := <-createDone:
		if err == nil {
			t.Fatal("expected Create to fail when canceled while waiting for teardown")
		}
	case <-time.After(time.Second):
		t.Fatal("Create remained blocked on teardownMu after request context cancellation")
	}

	close(releaseTeardown)

	select {
	case err := <-waitDone:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("wait did not finish after teardown was released")
	}

	// Ensure the aborted lock waiter releases teardownMu cleanly once teardown
	// completes, and that no create worker ran for the canceled request.
	deadline := time.Now().Add(time.Second)
	for {
		if s.teardownMu.TryLock() {
			s.teardownMu.Unlock()
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("teardownMu remained locked after aborted Create wait")
		}
		time.Sleep(5 * time.Millisecond)
	}

	select {
	case <-createEntered:
		t.Fatal("CreateContainer ran for an already-canceled Create request")
	default:
	}
}

func TestLifecycleRPCsWaitForContainerTeardown(t *testing.T) {
	resourcesAny, err := typeurl.MarshalAnyToProto(&specs.LinuxResources{})
	if err != nil {
		t.Fatal(err)
	}

	tests := []struct {
		name  string
		setup func(*vcmock.Sandbox, chan<- struct{})
		call  func(*service, string) error
	}{
		{
			name: "Start",
			setup: func(sb *vcmock.Sandbox, entered chan<- struct{}) {
				sb.StartContainerFunc = func(contID string) (vc.VCContainer, error) {
					entered <- struct{}{}
					return &vcmock.Container{}, nil
				}
			},
			call: func(s *service, id string) error {
				_, err := s.Start(context.Background(), &taskAPI.StartRequest{ID: id})
				return err
			},
		},
		{
			name: "Pause",
			setup: func(sb *vcmock.Sandbox, entered chan<- struct{}) {
				sb.PauseContainerFunc = func(contID string) error {
					entered <- struct{}{}
					return nil
				}
			},
			call: func(s *service, id string) error {
				_, err := s.Pause(context.Background(), &taskAPI.PauseRequest{ID: id})
				return err
			},
		},
		{
			name: "Resume",
			setup: func(sb *vcmock.Sandbox, entered chan<- struct{}) {
				sb.ResumeContainerFunc = func(contID string) error {
					entered <- struct{}{}
					return nil
				}
			},
			call: func(s *service, id string) error {
				_, err := s.Resume(context.Background(), &taskAPI.ResumeRequest{ID: id})
				return err
			},
		},
		{
			name: "Update",
			setup: func(sb *vcmock.Sandbox, entered chan<- struct{}) {
				sb.UpdateContainerFunc = func(containerID string, resources specs.LinuxResources) error {
					entered <- struct{}{}
					return nil
				}
			},
			call: func(s *service, id string) error {
				_, err := s.Update(context.Background(), &taskAPI.UpdateTaskRequest{
					ID:        id,
					Resources: resourcesAny,
				})
				return err
			},
		},
		{
			name: "ResizePty",
			setup: func(sb *vcmock.Sandbox, entered chan<- struct{}) {
				sb.WinsizeProcessFunc = func(containerID, processID string, height, width uint32) error {
					entered <- struct{}{}
					return nil
				}
			},
			call: func(s *service, id string) error {
				_, err := s.ResizePty(context.Background(), &taskAPI.ResizePtyRequest{
					ID:     id,
					Height: 24,
					Width:  80,
				})
				return err
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			teardownStarted := make(chan struct{})
			releaseTeardown := make(chan struct{})
			rpcEntered := make(chan struct{}, 1)
			defer func() {
				select {
				case <-releaseTeardown:
				default:
					close(releaseTeardown)
				}
			}()

			// Block WaitProcess for the sibling container (used by Start's
			// spawned wait goroutine) so it doesn't race with test cleanup.
			stopSiblingWait := make(chan struct{})
			defer close(stopSiblingWait)

			sandbox := &vcmock.Sandbox{
				MockID: testSandboxID,
				WaitProcessFunc: func(containerID, processID string) (int32, error) {
					if containerID == "sibling" {
						<-stopSiblingWait
					}
					return 0, nil
				},
				StopContainerFunc: func(contID string, force bool) (vc.VCContainer, error) {
					if contID == "init-container" {
						close(teardownStarted)
						<-releaseTeardown
					}
					return &vcmock.Container{}, nil
				},
			}
			tc.setup(sandbox, rpcEntered)

			s, err := newTestService(testSandboxID)
			if err != nil {
				t.Fatal(err)
			}
			defer s.cancel()
			s.sandbox = sandbox

			exitIOch := make(chan struct{})
			close(exitIOch)
			initCont := &container{
				id:       "init-container",
				cType:    vc.PodContainer,
				spec:     &specs.Spec{},
				status:   task.Status_RUNNING,
				exitIOch: exitIOch,
				exitCh:   make(chan uint32, 1),
			}
			sibling := &container{
				id:          "sibling",
				cType:       vc.PodContainer,
				spec:        &specs.Spec{},
				status:      task.Status_CREATED,
				exitIOch:    make(chan struct{}),
				stdinCloser: make(chan struct{}),
				exitCh:      make(chan uint32, 1),
			}
			s.containers[initCont.id] = initCont
			s.containers[sibling.id] = sibling

			waitDone := make(chan error, 1)
			go func() {
				_, err := wait(context.Background(), s, initCont, "")
				waitDone <- err
			}()

			select {
			case <-teardownStarted:
			case <-time.After(time.Second):
				t.Fatal("init container teardown did not start")
			}

			rpcStarted := make(chan struct{})
			rpcDone := make(chan error, 1)
			go func() {
				close(rpcStarted)
				rpcDone <- tc.call(s, sibling.id)
			}()
			<-rpcStarted

			select {
			case <-rpcEntered:
				t.Fatalf("%s entered virtcontainers concurrently with StopContainer", tc.name)
			case <-time.After(100 * time.Millisecond):
			}

			close(releaseTeardown)

			select {
			case err := <-waitDone:
				if err != nil {
					t.Fatal(err)
				}
			case <-time.After(time.Second):
				t.Fatal("wait did not finish after teardown was released")
			}

			select {
			case err := <-rpcDone:
				if err != nil {
					t.Fatalf("%s failed after teardown completed: %v", tc.name, err)
				}
			case <-time.After(time.Second):
				t.Fatalf("%s did not finish after teardown was released", tc.name)
			}

			select {
			case <-rpcEntered:
			default:
				t.Fatalf("%s never called into sandbox after teardown completed", tc.name)
			}
		})
	}
}

func TestWatchOOMEventsSynchronizesContainerLookup(t *testing.T) {
	const iterations = 200

	oomEvents := make(chan string, 1)
	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		GetOOMEventFunc: func(ctx context.Context) (string, error) {
			id, ok := <-oomEvents
			if !ok {
				return "", errors.New("Dead agent")
			}
			return id, nil
		},
	}

	s, err := newTestService(testSandboxID)
	if err != nil {
		t.Fatal(err)
	}
	defer s.cancel()
	s.events = make(chan interface{}, iterations)
	s.sandbox = sandbox

	watchDone := make(chan struct{})
	go func() {
		defer close(watchDone)
		watchOOMEvents(context.Background(), s)
	}()

	mutateDone := make(chan struct{})
	go func() {
		defer close(mutateDone)
		for i := 0; i < iterations; i++ {
			id := "container"
			s.mu.Lock()
			s.containers[id] = &container{
				id:   id,
				spec: &specs.Spec{},
			}
			s.mu.Unlock()

			s.mu.Lock()
			delete(s.containers, id)
			s.mu.Unlock()
		}
	}()

	for i := 0; i < iterations; i++ {
		oomEvents <- "container"
	}
	close(oomEvents)

	<-mutateDone
	select {
	case <-watchDone:
	case <-time.After(time.Second):
		t.Fatal("watchOOMEvents did not exit after Dead agent")
	}
}
