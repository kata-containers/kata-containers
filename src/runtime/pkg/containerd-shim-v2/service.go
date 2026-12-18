// Copyright (c) 2018 HyperHQ Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	sysexec "os/exec"
	"path/filepath"
	goruntime "runtime"
	"strings"
	"sync"
	"syscall"
	"time"

	eventstypes "github.com/containerd/containerd/api/events"
	bootapi "github.com/containerd/containerd/api/runtime/bootstrap/v1"
	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	runcoptions "github.com/containerd/containerd/api/types/runc/options"
	"github.com/containerd/containerd/api/types/task"
	cdruntime "github.com/containerd/containerd/v2/core/runtime"
	"github.com/containerd/containerd/v2/defaults"
	"github.com/containerd/containerd/v2/pkg/namespaces"
	cdshim "github.com/containerd/containerd/v2/pkg/shim"
	"github.com/containerd/containerd/v2/pkg/shutdown"
	"github.com/containerd/containerd/v2/plugins"
	"github.com/containerd/errdefs"
	"github.com/containerd/errdefs/pkg/errgrpc"
	"github.com/containerd/plugin"
	"github.com/containerd/plugin/registry"
	"github.com/containerd/ttrpc"
	"github.com/containerd/typeurl/v2"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils/katatrace"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/sparsediff"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/utils"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	vctypes "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/opencontainers/runtime-spec/specs-go"
	"github.com/pkg/errors"
	"github.com/sirupsen/logrus"
	otelTrace "go.opentelemetry.io/otel/trace"
	"golang.org/x/sys/unix"
	emptypb "google.golang.org/protobuf/types/known/emptypb"
	"google.golang.org/protobuf/types/known/timestamppb"
	criruntime "k8s.io/cri-api/pkg/apis/runtime/v1"
)

// shimTracingTags defines tags for the trace span
var shimTracingTags = map[string]string{
	"source":  "runtime",
	"package": "containerdshim",
}

const (
	// Define the service's channel size, which is used for
	// reaping the exited processes exit state and forwarding
	// it to containerd as the containerd event format.
	bufferSize = 32

	chSize      = 128
	exitCode255 = 255

	checkpointConfigDumpFile = "config.dump"
	checkpointSpecDumpFile   = "spec.dump"
	checkpointStatusDumpFile = "status.dump"
	checkpointStatusFile     = "status"
	checkpointStatsDumpFile  = "stats-dump"
)

type checkpointConfigDump struct {
	ID             string    `json:"id"`
	Name           string    `json:"name"`
	CheckpointedAt time.Time `json:"checkpointedTime"`
	// BlockDrives records the workload rootfs block drives captured alongside
	// the VM snapshot. Slot identifies the Firecracker drive slot so restore
	// can rebind the exported image to the same jailed placeholder.
	BlockDrives []checkpointBlockDrive `json:"block_drives,omitempty"`
	Source      *vc.RestoreSource      `json:"source,omitempty"`
}

type checkpointBlockDrive struct {
	ContainerID  string `json:"container_id"`
	GuestID      string `json:"guest_id"`
	BlockDriveID string `json:"block_drive_id"`
	Slot         string `json:"slot"`
	File         string `json:"file"` // rootfs-diff.<driveID> within the checkpoint dir
	Format       string `json:"format"`
	Size         int64  `json:"size"`
}

type checkpointContainerdStatus struct {
	CreatedAt  int64  `json:"CreatedAt"`
	StartedAt  int64  `json:"StartedAt"`
	FinishedAt int64  `json:"FinishedAt"`
	ExitCode   int32  `json:"ExitCode"`
	Pid        uint32 `json:"Pid"`
	Reason     string `json:"Reason"`
	Message    string `json:"Message"`
}

var (
	empty                          = &emptypb.Empty{}
	_     taskAPI.TTRPCTaskService = taskAPI.TTRPCTaskService(&service{})
	_     cdshim.TTRPCService      = (*service)(nil)
)

// concrete virtcontainer implementation
var vci vc.VC = &vc.VCImpl{}

// shimLog is logger for shim package
var shimLog = logrus.WithFields(logrus.Fields{
	"source": "containerd-kata-shim-v2",
	"name":   "containerd-shim-v2",
})

// shimManager implements cdshim.Shim so the kata shim binary can be launched
// by containerd v2 via cdshim.RunShim.
type shimManager struct{ name string }

// NewManager returns a cdshim.Shim for use with cdshim.RunShim.
func NewManager(name string) cdshim.Shim { return &shimManager{name: name} }

func (m *shimManager) Name() string { return m.name }

// legacyBootstrapAddress returns the bytes to write on stdout for legacy
// callers, which leave params.ContainerdVersion empty.
func legacyBootstrapAddress(params *bootapi.BootstrapParams, address string) ([]byte, bool) {
	if params.GetContainerdVersion() != "" {
		return nil, false
	}

	// No trailing newline: containerd 2.2.0 does not trim it.
	return []byte(address), true
}

// writeLegacyBootstrap writes the address to stdout and discards the SDK's
// protobuf write that follows by swapping os.Stdout to /dev/null.
func writeLegacyBootstrap(data []byte) error {
	if _, err := os.Stdout.Write(data); err != nil {
		return fmt.Errorf("write legacy bootstrap result: %w", err)
	}
	devNull, err := os.OpenFile(os.DevNull, os.O_WRONLY, 0)
	if err != nil {
		return fmt.Errorf("open /dev/null: %w", err)
	}
	os.Stdout = devNull
	return nil
}

// shimFlagValue returns the value of a flag registered by the shim SDK, or an
// empty string when the flag is not set.
func shimFlagValue(name string) string {
	if f := flag.Lookup(name); f != nil {
		return f.Value.String()
	}
	return ""
}

// resolveBootstrapIdentity returns the shim instance ID and containerd gRPC
// address to use for a "shim start" invocation.
//
// Modern containerd (>= 2.3.6) supplies both in the BootstrapParams it writes
// to stdin, and resolveBootstrapIdentity trusts them.
//
// Legacy callers do not. CRI-O sends no stdin, so the SDK's deprecated-fields
// fallback fills both in from the -id/-address flags and the GRPC_ADDRESS
// environment variable. containerd <= 2.2 and the 2.3.0 pre-releases send the
// task/runtime options types.Any on stdin instead: field 1 of types.Any is the
// type URL string and field 2 is the value bytes, so proto.Unmarshal silently
// succeeds and leaves InstanceID set to the options type URL (for example
// "runtimeoptions.v1.Options") and containerdAddress empty. In both cases the
// real values come from the deprecated -id/-address flags, which every caller
// sets (the SDK's own fallback reads the same flags).
func resolveBootstrapIdentity(params *bootapi.BootstrapParams, idFlag, addressFlag string) (id, containerdAddress string) {
	if params.GetContainerdVersion() != "" {
		return params.InstanceID, params.ContainerdGrpcAddress
	}

	id = idFlag
	if id == "" {
		// CRI-O and containerd <= 2.2 reach the deprecated-fields fallback,
		// which has already populated InstanceID correctly.
		id = params.InstanceID
	}

	containerdAddress = addressFlag
	if containerdAddress == "" {
		containerdAddress = params.ContainerdGrpcAddress
	}

	return id, containerdAddress
}

func (m *shimManager) start(ctx context.Context, params *bootapi.BootstrapParams) (_ *bootapi.BootstrapResult, retErr error) {
	id, containerdAddress := resolveBootstrapIdentity(params, shimFlagValue("id"), shimFlagValue("address"))

	bundlePath, err := os.Getwd()
	if err != nil {
		return nil, err
	}

	address, err := getAddress(ctx, bundlePath, containerdAddress, id)
	if err != nil {
		return nil, err
	}
	if address != "" {
		return &bootapi.BootstrapResult{Version: shimVersion, Address: address, Protocol: "ttrpc"}, nil
	}

	cmd, err := newCommand(ctx, id, containerdAddress)
	if err != nil {
		return nil, err
	}

	socketDir := params.GetSocketDir()
	if socketDir == "" {
		socketDir = filepath.Join(defaults.DefaultStateDir, "s")
	}
	// The main ttrpc socket must always be named without the debug
	// suffix. Callers that re-run "shim start" for containers joining an
	// existing sandbox (CRI-O, and containerd without the podsandbox
	// sandboxer) recompute this address in getAddress() with debug
	// hardcoded to false, and containerd's own shims keep the main socket
	// at the non-debug hash too (the debug hash is reserved for an extra
	// pprof socket). Mixing the two leaves containerd/CRI-O dialing a
	// path where no socket exists.
	address, err = cdshim.CreateSocketAddress(ctx, socketDir, containerdAddress, id, false)
	if err != nil {
		return nil, err
	}

	socket, err := cdshim.NewSocket(address)
	if err != nil {
		if !cdshim.SocketEaddrinuse(err) {
			return nil, err
		}
		if err := cdshim.RemoveSocket(address); err != nil {
			return nil, errors.Wrap(err, "remove already used socket")
		}
		if socket, err = cdshim.NewSocket(address); err != nil {
			return nil, err
		}
	}

	defer func() {
		if retErr != nil {
			socket.Close()
			_ = cdshim.RemoveSocket(address)
		}
	}()

	f, err := socket.File()
	if err != nil {
		return nil, err
	}

	cmd.ExtraFiles = append(cmd.ExtraFiles, f)

	goruntime.LockOSThread()
	if os.Getenv("SCHED_CORE") != "" {
		if err := utils.Create(utils.ProcessGroup); err != nil {
			return nil, errors.Wrap(err, "enable sched core support")
		}
	}

	if err := setupMntNs(); err != nil {
		return nil, err
	}

	if err := cmd.Start(); err != nil {
		return nil, err
	}

	goruntime.UnlockOSThread()

	defer func() {
		if retErr != nil {
			cmd.Process.Kill()
		}
	}()

	if err = cdshim.WritePidFile("shim.pid", cmd.Process.Pid); err != nil {
		return nil, err
	}
	return &bootapi.BootstrapResult{Version: shimVersion, Address: address, Protocol: "ttrpc"}, nil
}

// Start launches the shim daemon and returns its bootstrap result.
//
// Legacy callers receive the bare address on stdout; the SDK's protobuf
// write is discarded.
func (m *shimManager) Start(ctx context.Context, params *bootapi.BootstrapParams) (*bootapi.BootstrapResult, error) {
	result, err := m.start(ctx, params)
	if err != nil {
		return nil, err
	}
	if address, legacy := legacyBootstrapAddress(params, result.Address); legacy {
		if err := writeLegacyBootstrap(address); err != nil {
			return nil, err
		}
	}
	return result, nil
}

// Stop implements the binary "delete" action. The v1 SDK dispatched this to
// service.Cleanup through its shimToManager adapter (containerd@v1.7
// runtime/v2/shim/shim.go); the v2 SDK calls Manager.Stop directly, so the
// cleanup itself has to happen here. containerd invokes this when the shim
// is dead or unreachable (cleanupAfterDeadShim), and for containers in
// restored sandboxes when the shim does not advertise sandbox API support.
func (m *shimManager) Stop(ctx context.Context, id string) (cdshim.StopStatus, error) {
	dr, err := cleanupBundle(ctx, id)
	if err != nil {
		return cdshim.StopStatus{}, err
	}

	status := cdshim.StopStatus{
		Pid:        int(dr.Pid),
		ExitStatus: int(dr.ExitStatus),
	}
	if dr.ExitedAt != nil {
		status.ExitedAt = dr.ExitedAt.AsTime()
	}
	return status, nil
}

func (m *shimManager) Info(ctx context.Context, _ io.Reader) (*containerdtypes.RuntimeInfo, error) {
	return &containerdtypes.RuntimeInfo{
		Name: m.name,
		Version: &containerdtypes.RuntimeVersion{
			Version:  katautils.VERSION,
			Revision: katautils.COMMIT,
		},
	}, nil
}

// New constructs the kata shim service inside the forked shim process.
func New(ctx context.Context, id string, publisher cdshim.Publisher, shutdown func()) (*service, error) {
	shimLog = shimLog.WithFields(logrus.Fields{
		"sandbox": id,
		"pid":     os.Getpid(),
	})
	// Discard the log before shim init its log output. Otherwise
	// it will output into stdio, from which containerd would like
	// to get the shim's socket address.
	logrus.SetOutput(io.Discard)
	opts := ctx.Value(cdshim.OptsKey{}).(cdshim.Opts)
	if !opts.Debug {
		logrus.SetLevel(logrus.InfoLevel)
	}
	vci.SetLogger(ctx, shimLog)
	katautils.SetLogger(ctx, shimLog, shimLog.Logger.Level)

	ns, found := namespaces.Namespace(ctx)
	if !found {
		shimLog.WithField("phase", "namespace").Error("kata shim initialization failed: namespace missing")
		return nil, fmt.Errorf("shim namespace cannot be empty")
	}

	s := &service{
		id:         id,
		pid:        uint32(os.Getpid()),
		ctx:        ctx,
		containers: make(map[string]*container),
		events:     make(chan interface{}, chSize),
		ec:         make(chan exit, bufferSize),
		cancel:     shutdown,
		namespace:  ns,
	}

	go s.processExits()

	forwarder := s.newEventsForwarder(ctx, publisher)
	go forwarder.forward()

	shimLog.WithFields(logrus.Fields{
		"phase":     "new",
		"namespace": ns,
		"sandbox":   id,
	}).Info("kata shim initialization completed")
	return s, nil
}

type exit struct {
	timestamp time.Time
	id        string
	execid    string
	pid       uint32
	status    int
}

// service is the shim implementation of a remote shim over GRPC
type service struct {
	sandbox vc.VCSandbox

	ctx      context.Context
	rootCtx  context.Context // root context for tracing
	rootSpan otelTrace.Span

	containers map[string]*container

	config *oci.RuntimeConfig

	monitor chan error
	ec      chan exit

	events chan interface{}

	cancel func()

	id string

	// Namespace from upper container engine
	namespace string

	mu          sync.Mutex
	eventSendMu sync.Mutex

	// agentMetrics bounds guest metrics collection and keeps capability/failure
	// state local to this sandbox.
	agentMetrics agentMetricsState

	// teardownWg tracks in-flight sandbox teardown started from wait().
	// Shutdown() waits on it so the sandbox run directory (watched by
	// kata-monitor) is removed before the shim exits, without having to
	// hold s.mu across the slow guest shutdown (which would block the
	// Delete() RPC and make containerd fall back to the `shim delete`
	// binary).
	teardownWg sync.WaitGroup

	// teardownOnce guarantees the sandbox Stop/Delete runs exactly once even
	// when both wait() (normal/early exit) and watchSandbox() (killed-VMM)
	// try to tear the sandbox down.  Sandbox.Stop/Delete are not internally
	// synchronized, so this serializes the two paths without holding s.mu
	// across the teardown.
	teardownOnce sync.Once

	// teardownMu serializes per-container cleanup with whole-sandbox cleanup.
	// It is independent of s.mu so State, Stats, and Kill RPCs remain
	// responsive while teardown performs potentially slow guest or QMP work.
	// Lock order: container.teardownMu, then teardownMu, then mu.
	teardownMu sync.Mutex

	// tearingDown is set under mu before the sandbox is stopped and deleted.
	// That teardown runs without mu, and the virtcontainers sandbox is not
	// safe for concurrent use, so RPCs that call into it check this first.
	tearingDown bool

	// hypervisor pid, Since this shimv2 cannot get the container processes pid from VM,
	// thus for the returned values needed pid, just return the hypervisor's
	// pid directly.
	hpid uint32

	// shim's pid
	pid uint32
}

func newCommand(ctx context.Context, id, containerdAddress string) (*sysexec.Cmd, error) {
	ns, err := namespaces.NamespaceRequired(ctx)
	if err != nil {
		return nil, err
	}
	self, err := os.Executable()
	if err != nil {
		return nil, err
	}
	cwd, err := os.Getwd()
	if err != nil {
		return nil, err
	}
	args := []string{
		"-namespace", ns,
		"-address", containerdAddress,
		"-publish-binary", self,
		"-id", id,
	}
	opts := ctx.Value(cdshim.OptsKey{}).(cdshim.Opts)
	if opts.Debug {
		args = append(args, "-debug")
	}
	cmd := sysexec.Command(self, args...)
	cmd.Dir = cwd

	// Set the go max process to 2 in case the shim forks too much process
	cmd.Env = append(os.Environ(), "GOMAXPROCS=2")

	cmd.SysProcAttr = &syscall.SysProcAttr{
		Setpgid: true,
	}

	return cmd, nil
}

func setupMntNs() error {
	err := unix.Unshare(unix.CLONE_NEWNS)
	if err != nil {
		return err
	}

	err = unix.Mount("", "/", "", unix.MS_REC|unix.MS_SLAVE, "")
	if err != nil {
		err = fmt.Errorf("failed to mount with slave: %v", err)
		return err
	}

	err = unix.Mount("", "/", "", unix.MS_REC|unix.MS_SHARED, "")
	if err != nil {
		err = fmt.Errorf("failed to mount with shared: %v", err)
		return err
	}

	return nil
}

// StartShim is a binary call that starts a kata shimv2 service which will
// implement the ShimV2 APIs such as create/start/update etc containers.
func (s *service) StartShim(ctx context.Context, opts cdshim.StartOpts) (_ string, retErr error) {
	bundlePath, err := os.Getwd()
	if err != nil {
		return "", err
	}

	address, err := getAddress(ctx, bundlePath, opts.Address, opts.ID)
	if err != nil {
		return "", err
	}
	if address != "" {
		if err := cdshim.WriteAddress("address", address); err != nil {
			return "", err
		}
		return address, nil
	}

	cmd, err := newCommand(ctx, opts.ID, opts.ContainerdBinary, opts.Address)
	if err != nil {
		return "", err
	}

	address, err = cdshim.SocketAddress(ctx, opts.Address, opts.ID)
	if err != nil {
		return "", err
	}

	socket, err := cdshim.NewSocket(address)

	if err != nil {
		if !cdshim.SocketEaddrinuse(err) {
			return "", err
		}
		if err := cdshim.RemoveSocket(address); err != nil {
			return "", errors.Wrap(err, "remove already used socket")
		}
		if socket, err = cdshim.NewSocket(address); err != nil {
			return "", err
		}
	}

	defer func() {
		if retErr != nil {
			socket.Close()
			_ = cdshim.RemoveSocket(address)
		}
	}()

	f, err := socket.File()
	if err != nil {
		return "", err
	}

	cmd.ExtraFiles = append(cmd.ExtraFiles, f)

	goruntime.LockOSThread()
	if os.Getenv("SCHED_CORE") != "" {
		if err := utils.Create(utils.ProcessGroup); err != nil {
			return "", errors.Wrap(err, "enable sched core support")
		}
	}

	if err := setupMntNs(); err != nil {
		return "", err
	}

	shimLog.WithFields(logrus.Fields{
		"phase":   "start-process",
		"sandbox": opts.ID,
		"address": address,
	}).Info("starting kata shim child process")
	if err := cmd.Start(); err != nil {
		shimLog.WithError(err).WithField("phase", "start-process").Error("failed to start kata shim child process")
		return "", err
	}

	shimLog.WithFields(logrus.Fields{
		"phase":   "start-process",
		"sandbox": opts.ID,
		"pid":     cmd.Process.Pid,
		"address": address,
	}).Info("kata shim child process started")

	goruntime.UnlockOSThread()

	defer func() {
		if retErr != nil {
			cmd.Process.Kill()
		}
	}()

	if err = cdshim.WritePidFile("shim.pid", cmd.Process.Pid); err != nil {
		return "", err
	}
	if err = cdshim.WriteAddress("address", address); err != nil {
		return "", err
	}
	return address, nil
}

func (s *service) send(evt interface{}) {
	// for unit test, it will not initialize s.events
	if s.events != nil {
		s.events <- evt
	}
}

func (s *service) sendL(evt interface{}) {
	s.eventSendMu.Lock()
	if s.events != nil {
		s.events <- evt
	}
	s.eventSendMu.Unlock()
}

func getTopic(e interface{}) string {
	switch e.(type) {
	case *eventstypes.TaskCreate:
		return cdruntime.TaskCreateEventTopic
	case *eventstypes.TaskStart:
		return cdruntime.TaskStartEventTopic
	case *eventstypes.TaskOOM:
		return cdruntime.TaskOOMEventTopic
	case *eventstypes.TaskExit:
		return cdruntime.TaskExitEventTopic
	case *eventstypes.TaskDelete:
		return cdruntime.TaskDeleteEventTopic
	case *eventstypes.TaskExecAdded:
		return cdruntime.TaskExecAddedEventTopic
	case *eventstypes.TaskExecStarted:
		return cdruntime.TaskExecStartedEventTopic
	case *eventstypes.TaskPaused:
		return cdruntime.TaskPausedEventTopic
	case *eventstypes.TaskResumed:
		return cdruntime.TaskResumedEventTopic
	case *eventstypes.TaskCheckpointed:
		return cdruntime.TaskCheckpointedEventTopic
	default:
		shimLog.WithField("event-type", e).Warn("no topic for event type")
	}
	return cdruntime.TaskUnknownTopic
}

// cleanupBundle is the binary "delete" action: it tears down whatever the
// shim left behind for the container whose bundle is the current working
// directory (VM, network, mounts, runtime state) and returns that
// container's exit status.
func cleanupBundle(ctx context.Context, id string) (_ *taskAPI.DeleteResponse, err error) {
	span, spanCtx := katatrace.Trace(ctx, shimLog, "Cleanup", shimTracingTags)
	defer span.End()

	// Since the binary cleanup will return the DeleteResponse from stdout to
	// containerd, thus we must make sure there is no any outputs in stdout except
	// the returned response, thus here redirect the log to stderr in case there's
	// any log output to stdout.
	logrus.SetOutput(os.Stderr)

	defer func() {
		err = toGRPC(err)
	}()

	if id == "" {
		return nil, errgrpc.ToGRPCf(errdefs.ErrInvalidArgument, "the container id is empty, please specify the container id")
	}

	path, err := os.Getwd()
	if err != nil {
		return nil, err
	}

	ociSpec, err := compatoci.ParseConfigJSON(path)
	if err != nil {
		return nil, err
	}

	containerType, err := oci.ContainerType(ociSpec)
	if err != nil {
		return nil, err
	}
	if isVMRestoreSpec(ociSpec) {
		containerType = vc.SingleContainer
	}

	switch containerType {
	case vc.PodSandbox, vc.SingleContainer:
		err = cleanupContainer(spanCtx, id, id, path)
		if err != nil {
			return nil, err
		}
	case vc.PodContainer:
		sandboxID, err := oci.SandboxID(ociSpec)
		if err != nil {
			return nil, err
		}

		err = cleanupContainer(spanCtx, sandboxID, id, path)
		if err != nil {
			return nil, err
		}
	}

	return &taskAPI.DeleteResponse{
		ExitedAt:   timestamppb.New(time.Now()),
		ExitStatus: 128 + uint32(unix.SIGKILL),
	}, nil
}

// Create a new sandbox or container with the underlying OCI runtime
func (s *service) Create(ctx context.Context, r *taskAPI.CreateTaskRequest) (_ *taskAPI.CreateTaskResponse, err error) {
	shimLog.WithFields(logrus.Fields{
		"container":          r.ID,
		"checkpoint_present": r.Checkpoint != "",
		"checkpoint_path":    r.Checkpoint,
		"bundle":             r.Bundle,
		"phase":              "create-rpc",
	}).Info("kata shim Create RPC received")
	defer shimLog.WithField("container", r.ID).Debug("Create() end")
	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("create").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	if err := katautils.VerifyContainerID(r.ID); err != nil {
		return nil, err
	}

	if err := s.checkSandboxLive(); err != nil {
		return nil, err
	}

	type Result struct {
		container *container
		err       error
	}
	ch := make(chan Result, 1)
	go func() {
		container, err := create(ctx, s, r)
		ch <- Result{container, err}
	}()

	select {
	case <-ctx.Done():
		shimLog.WithFields(logrus.Fields{
			"container":  r.ID,
			"phase":      "create-rpc",
			"checkpoint": r.Checkpoint,
			"elapsed_ms": time.Since(start).Milliseconds(),
		}).WithError(ctx.Err()).Error("kata shim Create RPC context done")
		return nil, errors.Errorf("create container timeout: %v", r.ID)
	case res := <-ch:
		if res.err != nil {
			shimLog.WithFields(logrus.Fields{
				"container":  r.ID,
				"phase":      "create-rpc",
				"checkpoint": r.Checkpoint,
			}).WithError(res.err).Error("kata shim Create RPC failed")
			return nil, res.err
		}
		container := res.container
		container.status = task.Status_CREATED

		s.containers[r.ID] = container

		s.send(&eventstypes.TaskCreate{
			ContainerID: r.ID,
			Bundle:      r.Bundle,
			Rootfs:      r.Rootfs,
			IO: &eventstypes.TaskIO{
				Stdin:    r.Stdin,
				Stdout:   r.Stdout,
				Stderr:   r.Stderr,
				Terminal: r.Terminal,
			},
			Checkpoint: r.Checkpoint,
			Pid:        s.hpid,
		})

		return &taskAPI.CreateTaskResponse{
			Pid: s.hpid,
		}, nil
	}
}

// Start a process
func (s *service) Start(ctx context.Context, r *taskAPI.StartRequest) (_ *taskAPI.StartResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("Start() start")
	defer shimLog.WithField("container", r.ID).Debug("Start() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Start", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("start").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	// A restored VM is already running when the first Start handoff completes.
	// Do not create a second IO copier and WaitProcess waiter if containerd
	// repeats that handoff.
	if r.ExecID == "" && c.restored && c.status == task.Status_RUNNING {
		shimLog.WithField("container", c.id).Info("Ignoring duplicate Start for restored container")
		return &taskAPI.StartResponse{Pid: s.hpid}, nil
	}

	// hold the send lock so that the start events are sent before any exit events in the error case
	s.eventSendMu.Lock()
	defer s.eventSendMu.Unlock()

	// start a container
	if r.ExecID == "" {
		err = startContainer(spanCtx, s, c)
		if err != nil {
			return nil, errgrpc.ToGRPC(err)
		}
		s.send(&eventstypes.TaskStart{
			ContainerID: c.id,
			Pid:         s.hpid,
		})
	} else {
		// start an exec
		_, err = startExec(spanCtx, s, r.ID, r.ExecID)
		if err != nil {
			return nil, errgrpc.ToGRPC(err)
		}
		s.send(&eventstypes.TaskExecStarted{
			ContainerID: c.id,
			ExecID:      r.ExecID,
			Pid:         s.hpid,
		})
	}

	return &taskAPI.StartResponse{
		Pid: s.hpid,
	}, nil
}

// Delete the initial process and container
func (s *service) Delete(ctx context.Context, r *taskAPI.DeleteRequest) (_ *taskAPI.DeleteResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("Delete() start")
	defer shimLog.WithField("container", r.ID).Debug("Delete() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Delete", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("delete").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	// TaskExit can cause containerd to issue Delete while wait() is still
	// finishing container or sandbox teardown. The container's own lock waits
	// for that, and teardownMu serializes this cleanup with any other one,
	// both without holding s.mu so State, Stats, and Kill remain responsive.
	var locked *container
	if r.ExecID == "" {
		s.mu.Lock()
		c, err := s.getContainer(r.ID)
		s.mu.Unlock()
		if err != nil {
			return nil, err
		}

		locked = c
		c.teardownMu.Lock()
		defer c.teardownMu.Unlock()
		s.teardownMu.Lock()
		defer s.teardownMu.Unlock()
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	// Looked up again: while this waited for the locks, another Delete may
	// have removed the container, and a Create may have reused its ID.
	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}
	if locked != nil && c != locked {
		return nil, errgrpc.ToGRPCf(errdefs.ErrNotFound, "container %s was deleted while waiting for its teardown", r.ID)
	}

	if r.ExecID == "" {
		if err = deleteContainer(spanCtx, s, c); err != nil {
			return nil, err
		}

		s.send(&eventstypes.TaskDelete{
			ContainerID: c.id,
			Pid:         s.hpid,
			ExitStatus:  c.exit,
			ExitedAt:    timestamppb.New(c.exitTime),
		})

		return &taskAPI.DeleteResponse{
			ExitStatus: c.exit,
			ExitedAt:   timestamppb.New(c.exitTime),
			Pid:        s.hpid,
		}, nil
	}
	// deal with the exec case
	execs, err := c.getExec(r.ExecID)
	if err != nil {
		return nil, err
	}

	c.deleteExec(r.ExecID)

	return &taskAPI.DeleteResponse{
		ExitStatus: uint32(execs.exitCode),
		ExitedAt:   timestamppb.New(execs.exitTime),
		Pid:        s.hpid,
	}, nil
}

// Exec an additional process inside the container
func (s *service) Exec(ctx context.Context, r *taskAPI.ExecProcessRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("Exec() start")
	defer shimLog.WithField("container", r.ID).Debug("Exec() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "Exec", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		rpcDurationsHistogram.WithLabelValues("exec").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
		err = toGRPC(err)
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	if e, _ := c.getExec(r.ExecID); e != nil {
		return nil, errgrpc.ToGRPCf(errdefs.ErrAlreadyExists, "id %s", r.ExecID)
	}

	execs, err := newExec(c, r.Stdin, r.Stdout, r.Stderr, r.Terminal, r.Spec)
	if err != nil {
		return nil, errgrpc.ToGRPC(err)
	}

	c.setExec(r.ExecID, execs)

	s.send(&eventstypes.TaskExecAdded{
		ContainerID: c.id,
		ExecID:      r.ExecID,
	})

	return empty, nil
}

// ResizePty of a process
func (s *service) ResizePty(ctx context.Context, r *taskAPI.ResizePtyRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("ResizePty() start")
	defer shimLog.WithField("container", r.ID).Debug("ResizePty() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "ResizePty", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("resize_pty").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	processID := c.initProcessID()
	if r.ExecID != "" {
		execs, err := c.getExec(r.ExecID)
		if err != nil {
			return nil, err
		}
		execs.tty.height = r.Height
		execs.tty.width = r.Width

		processID = execs.id

	}
	err = s.sandbox.WinsizeProcess(spanCtx, c.id, processID, r.Height, r.Width)
	if err != nil {
		return nil, err
	}

	return empty, err
}

// State returns runtime state information for a process
func (s *service) State(ctx context.Context, r *taskAPI.StateRequest) (_ *taskAPI.StateResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("State() start")
	defer shimLog.WithField("container", r.ID).Debug("State() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "State", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("state").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	if r.ExecID == "" {
		return &taskAPI.StateResponse{
			ID:         c.id,
			Bundle:     c.bundle,
			Pid:        s.hpid,
			Status:     c.status,
			Stdin:      c.stdin,
			Stdout:     c.stdout,
			Stderr:     c.stderr,
			Terminal:   c.terminal,
			ExitStatus: c.exit,
			ExitedAt:   timestamppb.New(c.exitTime),
		}, nil
	}

	// deal with exec case
	execs, err := c.getExec(r.ExecID)
	if err != nil {
		return nil, err
	}

	return &taskAPI.StateResponse{
		ID:         execs.id,
		Bundle:     c.bundle,
		Pid:        s.hpid,
		Status:     execs.status,
		Stdin:      execs.tty.stdin,
		Stdout:     execs.tty.stdout,
		Stderr:     execs.tty.stderr,
		Terminal:   execs.tty.terminal,
		ExitStatus: uint32(execs.exitCode),
		ExitedAt:   timestamppb.New(execs.exitTime),
	}, nil
}

// Pause the container
func (s *service) Pause(ctx context.Context, r *taskAPI.PauseRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("Pause() start")
	defer shimLog.WithField("container", r.ID).Debug("Pause() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Pause", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("pause").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	if err = s.checkSandboxLive(); err != nil {
		return nil, err
	}

	c.status = task.Status_PAUSING

	err = s.sandbox.PauseContainer(spanCtx, r.ID)
	if err == nil {
		c.status = task.Status_PAUSED
		s.send(&eventstypes.TaskPaused{
			ContainerID: c.id,
		})
		return empty, nil
	}

	if status, err := s.getContainerStatus(c.id); err != nil {
		c.status = task.Status_UNKNOWN
	} else {
		c.status = status
	}

	return empty, err
}

// Resume the container
func (s *service) Resume(ctx context.Context, r *taskAPI.ResumeRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("Resume() start")
	defer shimLog.WithField("container", r.ID).Debug("Resume() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Resume", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("resume").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	if err = s.checkSandboxLive(); err != nil {
		return nil, err
	}

	err = s.sandbox.ResumeContainer(spanCtx, c.id)
	if err == nil {
		c.status = task.Status_RUNNING
		s.send(&eventstypes.TaskResumed{
			ContainerID: c.id,
		})
		return empty, nil
	}

	if status, err := s.getContainerStatus(c.id); err != nil {
		c.status = task.Status_UNKNOWN
	} else {
		c.status = status
	}

	return empty, err
}

// Kill a process with the provided signal
func (s *service) Kill(ctx context.Context, r *taskAPI.KillRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("Kill() start")
	defer shimLog.WithField("container", r.ID).Debug("Kill() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Kill", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("kill").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	signum := syscall.Signal(r.Signal)

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	processStatus := c.status
	processID := c.initProcessID()
	if r.ExecID != "" {
		execs, err := c.getExec(r.ExecID)
		if err != nil {
			return nil, err
		}
		processID = execs.id
		if processID == "" {
			shimLog.WithFields(logrus.Fields{
				"sandbox":   s.sandbox.ID(),
				"container": c.id,
				"exec-id":   r.ExecID,
			}).Debug("Id of exec process to be signalled is empty")
			return empty, errors.New("The exec process does not exist")
		}
		processStatus = execs.status
	} else {
		r.All = true
	}

	// According to CRI specs, kubelet will call StopPodSandbox()
	// at least once before calling RemovePodSandbox, and this call
	// is idempotent, and must not return an error if all relevant
	// resources have already been reclaimed. And in that call it will
	// send a SIGKILL signal first to try to stop the container, thus
	// once the container has terminated, here should ignore this signal
	// and return directly.
	if (signum == syscall.SIGKILL || signum == syscall.SIGTERM) && processStatus == task.Status_STOPPED {
		shimLog.WithFields(logrus.Fields{
			"sandbox":   s.sandbox.ID(),
			"container": c.id,
			"exec-id":   r.ExecID,
		}).Debug("process has already stopped")
		return empty, nil
	}

	// The teardown stops every process anyway, and StopPodSandbox expects
	// Kill to succeed while it runs.
	if s.tearingDown {
		shimLog.WithFields(logrus.Fields{
			"sandbox":   s.sandbox.ID(),
			"container": c.id,
			"exec-id":   r.ExecID,
		}).Debug("sandbox is being torn down, not signalling the process")
		return empty, nil
	}

	return empty, s.sandbox.SignalProcess(spanCtx, c.id, processID, signum, r.All)
}

// Pids returns all pids inside the container
// Since for kata, it cannot get the process's pid from VM,
// thus only return the hypervisor's pid directly.
func (s *service) Pids(ctx context.Context, r *taskAPI.PidsRequest) (_ *taskAPI.PidsResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("Pids() start")
	defer shimLog.WithField("container", r.ID).Debug("Pids() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "Pids", shimTracingTags)
	defer span.End()

	var processes []*task.ProcessInfo

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("pids").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	pInfo := task.ProcessInfo{
		Pid: s.hpid,
	}
	processes = append(processes, &pInfo)

	return &taskAPI.PidsResponse{
		Processes: processes,
	}, nil
}

// CloseIO of a process
func (s *service) CloseIO(ctx context.Context, r *taskAPI.CloseIORequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("CloseIO() start")
	defer shimLog.WithField("container", r.ID).Debug("CloseIO() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "CloseIO", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("close_io").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	stdin := c.stdinPipe
	stdinCloser := c.stdinCloser

	if r.ExecID != "" {
		execs, err := c.getExec(r.ExecID)
		if err != nil {
			return nil, err
		}
		stdin = execs.stdinPipe
		stdinCloser = execs.stdinCloser
	}

	// wait until the stdin io copy terminated, otherwise
	// some contents would not be forwarded to the process.
	<-stdinCloser
	if err := stdin.Close(); err != nil {
		return nil, errors.Wrap(err, "close stdin")
	}

	return empty, nil
}

// Checkpoint saves a Firecracker VM-state artifact for a container with a
// read-only rootfs. Writable rootfs checkpoint and restore are not supported.
func (s *service) Checkpoint(ctx context.Context, r *taskAPI.CheckpointTaskRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithFields(logrus.Fields{
		"container": r.ID,
		"phase":     "checkpoint",
	}).Info("checkpoint request started")
	defer func() {
		shimLog.WithFields(logrus.Fields{
			"container": r.ID,
			"phase":     "checkpoint",
			"outcome":   map[bool]string{true: "failed", false: "succeeded"}[err != nil],
		}).Info("checkpoint request finished")
	}()
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Checkpoint", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("checkpoint").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	checkpointPaths, err := checkpointPathsFromRequest(r)
	if err != nil {
		return nil, err
	}

	if err := s.ensureCheckpointBackendSupported(); err != nil {
		return nil, err
	}
	if err := s.ensureCheckpointRootfsSupported(c); err != nil {
		return nil, err
	}
	var source *vc.RestoreSource
	if c.cType == vc.PodContainer {
		provider, ok := s.sandbox.(interface {
			GetRestoreSource(string) (*vc.RestoreSource, error)
		})
		if !ok {
			return nil, fmt.Errorf("sandbox cannot export source identity")
		}
		source, err = provider.GetRestoreSource(c.id)
		if err != nil {
			return nil, err
		}
		if err := source.Validate(); err != nil {
			return nil, err
		}
	}

	// The rootfs diff export runs inside the pause window below, so its
	// destination must exist before the VM is paused.
	if err := os.MkdirAll(checkpointPaths.ImagePath, 0o700); err != nil {
		return nil, err
	}

	if err := s.sandbox.PauseVM(spanCtx); err != nil {
		return nil, err
	}

	// Writable-rootfs drives must be exported inside the pause window: once
	// the VM resumes, the guest rewrites the same thin device and the export
	// would tear against the VM snapshot. Restore is impossible from a
	// memory/state pair whose rootfs is newer than the snapshot.
	var blockDrives []checkpointBlockDrive
	exportRootfs := func() error {
		var err error
		blockDrives, err = s.writeCheckpointRootfsDiffs(checkpointPaths.ImagePath)
		return err
	}

	if err := s.sandbox.SaveVM(); err != nil {
		if exportErr := exportRootfs(); exportErr != nil {
			shimLog.WithError(exportErr).Warn("rootfs diff export skipped after failed SaveVM")
		}
		if resumeErr := s.sandbox.ResumeVM(spanCtx); resumeErr != nil {
			return nil, errors.Wrapf(err, "resume VM after checkpoint failure: %v", resumeErr)
		}
		return nil, err
	}

	if err := exportRootfs(); err != nil {
		if resumeErr := s.sandbox.ResumeVM(spanCtx); resumeErr != nil {
			return nil, errors.Wrapf(err, "resume VM after rootfs export failure: %v", resumeErr)
		}
		return nil, err
	}

	if err := s.sandbox.ResumeVM(spanCtx); err != nil {
		return nil, err
	}

	if err := s.writeCheckpointArtifacts(spanCtx, c, checkpointPaths, blockDrives, source); err != nil {
		return nil, err
	}

	s.sendL(&eventstypes.TaskCheckpointed{ContainerID: r.ID, Checkpoint: checkpointPaths.ImagePath})

	return empty, nil
}

type checkpointPaths struct {
	ImagePath string
	WorkPath  string
}

func (s *service) checkpointHypervisorType() vc.HypervisorType {
	if s != nil && s.config != nil && s.config.HypervisorType != "" {
		return s.config.HypervisorType
	}
	if s != nil && s.sandbox != nil {
		return s.sandbox.Status().Hypervisor
	}
	return ""
}

func (s *service) ensureCheckpointBackendSupported() error {
	hypervisorType := s.checkpointHypervisorType()
	if hypervisorType != vc.FirecrackerHypervisor {
		return fmt.Errorf("checkpoint is not supported for hypervisor %q", hypervisorType)
	}
	return nil
}

// ensureCheckpointRootfsSupported rejects checkpoints whose writable rootfs
// cannot be exported. With block-backed rootfs (devmapper thin devices) the
// drive image is exported alongside the VM snapshot and staged back into the
// restore target's drive pool, so writable rootfs is supported there.
func (s *service) ensureCheckpointRootfsSupported(c *container) error {
	if c == nil || c.spec == nil || c.spec.Root == nil || c.spec.Root.Readonly {
		return nil
	}

	drives := s.sandbox.GetContainerBlockDrives()
	if len(drives) == 0 {
		return fmt.Errorf("checkpoint with writable rootfs is not supported: no exportable block drive found for the workload rootfs")
	}
	return nil
}

func checkpointPathsFromRequest(r *taskAPI.CheckpointTaskRequest) (checkpointPaths, error) {
	if r == nil {
		return checkpointPaths{}, fmt.Errorf("missing checkpoint request")
	}

	imagePath := r.Path
	workPath := r.Path

	if r.Options != nil {
		var opts runcoptions.CheckpointOptions
		if err := typeurl.UnmarshalTo(r.Options, &opts); err != nil {
			return checkpointPaths{}, err
		}
		if opts.ImagePath != "" {
			imagePath = opts.ImagePath
		}
		if opts.WorkPath != "" {
			workPath = opts.WorkPath
		}
	}

	if imagePath == "" {
		return checkpointPaths{}, fmt.Errorf("missing checkpoint image path")
	}
	if workPath == "" {
		workPath = imagePath
	}

	return checkpointPaths{
		ImagePath: imagePath,
		WorkPath:  workPath,
	}, nil
}

func (s *service) writeCheckpointArtifacts(ctx context.Context, c *container, paths checkpointPaths, blockDrives []checkpointBlockDrive, source *vc.RestoreSource) error {
	criPath := checkpointCRIPath(c.id)
	for _, dir := range []string{paths.ImagePath, paths.WorkPath, criPath} {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return err
		}
	}

	// rootfs diffs were exported inside the pause window by the caller;
	// fan them out to the CRI copy here.
	for _, dir := range []string{criPath} {
		for _, bd := range blockDrives {
			if err := copyCheckpointFile(filepath.Join(paths.ImagePath, bd.File), filepath.Join(dir, bd.File)); err != nil {
				return fmt.Errorf("copy rootfs diff %s to %s: %w", bd.File, dir, err)
			}
		}
	}

	for _, dir := range []string{paths.ImagePath, criPath} {
		if err := s.writeCheckpointVMSnapshot(dir); err != nil {
			return err
		}
	}

	for _, dir := range []string{paths.ImagePath, criPath} {
		if err := writeCheckpointConfigDump(dir, c.id, blockDrives, source); err != nil {
			return err
		}
		if err := writeCheckpointSpecDump(dir, c.spec); err != nil {
			return err
		}
		if err := s.writeCheckpointStatusDump(dir, c.id); err != nil {
			return err
		}
		if err := s.writeContainerdStatusFile(dir, c.id); err != nil {
			return err
		}
	}
	for _, dir := range []string{paths.WorkPath, criPath} {
		if err := s.writeCheckpointStatsDump(ctx, dir, c.id); err != nil {
			// Stats are telemetry only. The VM snapshot and restore metadata are
			// already durable, and the agent may be reconnecting after SaveVM.
			shimLog.WithFields(logrus.Fields{
				"container": c.id,
				"path":      dir,
			}).WithError(err).Warn("checkpoint stats dump unavailable; continuing")
		}
	}
	return nil
}

// writeCheckpointRootfsDiffs exports every writable workload rootfs block
// drive to a sparse raw image (rootfs-diff.<driveID>) inside the checkpoint
// directory. We export all drives concurrently because the two writable drives
// (workload + infra rootfs) are independent thin devices; serializing them
// doubled the pause window, which directly delays the source VM resuming.
//
// dd conv=sparse keeps each export proportional to written data (10G thin
// device with 23-31M used exports at ~30M). SEEK_DATA cannot be used here: the
// source is a devmapper block device, where SEEK_DATA returns EINVAL, so a
// sparse-copy would fall back to materializing the full device. The target
// re-binds the image to the same Firecracker drive slot recorded in
// config.dump.
func (s *service) writeCheckpointRootfsDiffs(checkpointPath string) ([]checkpointBlockDrive, error) {
	if s == nil || s.sandbox == nil {
		return nil, fmt.Errorf("missing sandbox for rootfs diff export")
	}
	drives := s.sandbox.GetContainerBlockDrives()
	if len(drives) == 0 {
		return nil, nil
	}

	results := make([]rootfsDiffExport, len(drives))
	var wg sync.WaitGroup
	for i, d := range drives {
		wg.Add(1)
		go func(i int, d vc.ContainerBlockDrive) {
			defer wg.Done()
			results[i] = exportRootfsDiff(checkpointPath, d)
		}(i, d)
	}
	wg.Wait()

	exported := make([]checkpointBlockDrive, 0, len(drives))
	for i, r := range results {
		if r.err != nil {
			return nil, fmt.Errorf("export rootfs drive %s (%s): %w", drives[i].BlockDriveID, drives[i].DriveFile, r.err)
		}
		exported = append(exported, r.drive)
	}
	return exported, nil
}

type rootfsDiffExport struct {
	drive checkpointBlockDrive
	err   error
}

func exportRootfsDiff(checkpointPath string, d vc.ContainerBlockDrive) (result rootfsDiffExport) {
	stat, err := os.Stat(d.DriveFile)
	if err != nil {
		return rootfsDiffExport{err: fmt.Errorf("stat rootfs drive %s: %w", d.DriveFile, err)}
	}
	name := fmt.Sprintf("rootfs-diff.%s", d.BlockDriveID)
	dst := filepath.Join(checkpointPath, name)
	// bs=4M keeps the dd runtime bounded on multi-GB devices while
	// conv=sparse preserves hole structure of the thin device.
	cmd := sysexec.Command("dd", fmt.Sprintf("if=%s", d.DriveFile), fmt.Sprintf("of=%s", dst), "bs=4M", "conv=sparse,noerror")
	if out, err := cmd.CombinedOutput(); err != nil {
		os.Remove(dst)
		return rootfsDiffExport{err: fmt.Errorf("%w: %s", err, string(out))}
	}
	shimLog.WithFields(logrus.Fields{
		"container":    d.ContainerID,
		"block_drive":  d.BlockDriveID,
		"drive_file":   d.DriveFile,
		"export":       dst,
		"device_bytes": stat.Size(),
	}).Info("checkpoint rootfs diff exported")
	return rootfsDiffExport{drive: checkpointBlockDrive{
		ContainerID:  d.ContainerID,
		GuestID:      d.GuestID,
		BlockDriveID: d.BlockDriveID,
		Slot:         d.Slot,
		File:         name,
		Format:       "raw",
		Size:         stat.Size(),
	}}
}

func (s *service) writeCheckpointVMSnapshot(checkpointPath string) error {
	if s == nil || s.sandbox == nil {
		return fmt.Errorf("missing sandbox for checkpoint VM snapshot")
	}

	hypervisorConfig := s.sandbox.Status().HypervisorConfig
	snapshotPaths := map[string]string{
		"memory": hypervisorConfig.MemoryPath,
		"state":  hypervisorConfig.DevicesStatePath,
	}
	for name, sourcePath := range snapshotPaths {
		if strings.TrimSpace(sourcePath) == "" {
			return fmt.Errorf("missing %s VM snapshot source path", name)
		}
		if err := copyCheckpointFile(sourcePath, filepath.Join(checkpointPath, name)); err != nil {
			return err
		}
	}

	return nil
}

func copyCheckpointFile(sourcePath, destinationPath string) (retErr error) {
	// Do not follow a replaced symlink or block while opening a special file.
	source, err := os.OpenFile(sourcePath, os.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK, 0)
	if err != nil {
		return fmt.Errorf("open checkpoint source %s: %w", sourcePath, err)
	}
	defer source.Close()
	sourceInfo, err := source.Stat()
	if err != nil {
		return fmt.Errorf("stat checkpoint source %s: %w", sourcePath, err)
	}
	if !sourceInfo.Mode().IsRegular() || sourceInfo.Size() == 0 {
		return fmt.Errorf("checkpoint source %s must be a nonempty regular file", sourcePath)
	}
	if destinationInfo, err := os.Lstat(destinationPath); err == nil && os.SameFile(sourceInfo, destinationInfo) {
		return nil
	}

	destination, err := os.CreateTemp(filepath.Dir(destinationPath), ".checkpoint-*")
	if err != nil {
		return fmt.Errorf("create checkpoint destination %s: %w", destinationPath, err)
	}
	destinationName := destination.Name()
	if err := destination.Close(); err != nil {
		_ = os.Remove(destinationName)
		return fmt.Errorf("close checkpoint destination %s: %w", destinationPath, err)
	}
	defer func() {
		if err := os.Remove(destinationName); err != nil && !os.IsNotExist(err) {
			retErr = fmt.Errorf("checkpoint temporary cleanup failed: %w (copy result: %v)", err, retErr)
		}
	}()
	// Checkpoint payloads include 10 GiB-logical sparse rootfs diffs. A plain
	// io.Copy materializes every hole and writes the full logical size; use the
	// clone/sparse-aware copy so this scales with allocated data extents.
	if _, _, copyErr := sparsediff.StageOrCopy(sourcePath, destinationName); copyErr != nil {
		return fmt.Errorf("copy checkpoint source %s to %s: %w", sourcePath, destinationPath, copyErr)
	}
	destinationInfo, err := os.Lstat(destinationName)
	if err != nil {
		return fmt.Errorf("stat checkpoint destination %s: %w", destinationPath, err)
	}
	if !destinationInfo.Mode().IsRegular() || destinationInfo.Size() != sourceInfo.Size() {
		return fmt.Errorf("checkpoint source %s changed size during copy", sourcePath)
	}
	if err := os.Rename(destinationName, destinationPath); err != nil {
		return fmt.Errorf("publish checkpoint destination %s: %w", destinationPath, err)
	}
	return nil
}

var checkpointCRIPath = func(containerID string) string {
	return filepath.Join("/var/lib/containerd/io.containerd.grpc.v1.cri/containers", containerID)
}

func writeCheckpointConfigDump(checkpointPath, containerID string, blockDrives []checkpointBlockDrive, source *vc.RestoreSource) error {
	if source != nil {
		containerID = source.Workload.GuestID
	}
	cfg := checkpointConfigDump{
		ID:             containerID,
		Name:           containerID,
		CheckpointedAt: time.Now(),
		BlockDrives:    blockDrives,
		Source:         source,
	}
	return writeCheckpointJSONFile(checkpointPath, checkpointConfigDumpFile, &cfg)
}

func writeCheckpointSpecDump(checkpointPath string, spec *specs.Spec) error {
	if spec == nil {
		spec = &specs.Spec{}
	}
	return writeCheckpointJSONFile(checkpointPath, checkpointSpecDumpFile, spec)
}

func (s *service) writeCheckpointStatusDump(checkpointPath, containerID string) error {
	status, err := s.sandbox.StatusContainer(containerID)
	if err != nil {
		return err
	}

	dump := &criruntime.ContainerStatus{
		Id:        containerID,
		Metadata:  &criruntime.ContainerMetadata{Name: containerID},
		State:     checkpointContainerState(status.State.State),
		StartedAt: status.StartTime.UnixNano(),
		Annotations: func() map[string]string {
			if status.Annotations == nil {
				return map[string]string{}
			}
			return status.Annotations
		}(),
	}
	return writeCheckpointJSONFile(checkpointPath, checkpointStatusDumpFile, dump)
}

func checkpointContainerState(state types.StateString) criruntime.ContainerState {
	switch state {
	case types.StateRunning:
		return criruntime.ContainerState_CONTAINER_RUNNING
	case types.StateStopped:
		return criruntime.ContainerState_CONTAINER_EXITED
	case types.StateReady:
		return criruntime.ContainerState_CONTAINER_CREATED
	default:
		return criruntime.ContainerState_CONTAINER_UNKNOWN
	}
}

func (s *service) writeContainerdStatusFile(checkpointPath, containerID string) error {
	status, err := s.sandbox.StatusContainer(containerID)
	if err != nil {
		return err
	}

	containerdStatus := checkpointContainerdStatus{
		Pid: s.hpid,
	}
	if !status.StartTime.IsZero() {
		containerdStatus.StartedAt = status.StartTime.UnixNano()
	}
	if status.State.State == types.StateStopped {
		containerdStatus.FinishedAt = time.Now().UnixNano()
	}

	return writeCheckpointJSONFile(checkpointPath, checkpointStatusFile, &containerdStatus)
}

func (s *service) writeCheckpointStatsDump(ctx context.Context, checkpointPath, containerID string) error {
	containerStats, err := s.sandbox.StatsContainer(ctx, containerID)
	if err != nil {
		return err
	}

	statsDump := map[string]uint64{}
	if containerStats.CgroupStats != nil {
		statsDump["memory_usage"] = containerStats.CgroupStats.MemoryStats.Usage.Usage
		statsDump["memory_limit"] = containerStats.CgroupStats.MemoryStats.Usage.Limit
		statsDump["cpu_total_usage"] = containerStats.CgroupStats.CPUStats.CPUUsage.TotalUsage
	}

	return writeCheckpointJSONFile(checkpointPath, checkpointStatsDumpFile, statsDump)
}

func writeCheckpointJSONFile(checkpointPath, fileName string, value interface{}) error {
	data, err := json.MarshalIndent(value, "", "  ")
	if err != nil {
		return err
	}

	return os.WriteFile(filepath.Join(checkpointPath, fileName), data, 0o600)
}

// Connect returns shim information such as the shim's pid
func (s *service) Connect(ctx context.Context, r *taskAPI.ConnectRequest) (_ *taskAPI.ConnectResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("Connect() start")
	defer shimLog.WithField("container", r.ID).Debug("Connect() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "Connect", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("connect").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	return &taskAPI.ConnectResponse{
		ShimPid: s.pid,
		// Since kata cannot get the container's pid in VM, thus only return the hypervisor's pid.
		TaskPid: s.hpid,
	}, nil
}

// RegisterTTRPC registers the task service on the ttrpc server.
// This satisfies cdshim.TTRPCService so RunShim picks up the service.
func (s *service) RegisterTTRPC(server *ttrpc.Server) error {
	taskAPI.RegisterTTRPCTaskService(server, s)
	return nil
}

func (s *service) Shutdown(ctx context.Context, r *taskAPI.ShutdownRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("Shutdown() start")
	defer shimLog.WithField("container", r.ID).Debug("Shutdown() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "Shutdown", shimTracingTags)

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("shutdown").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	if len(s.containers) != 0 {
		s.mu.Unlock()

		span.End()
		s.rootSpan.End()
		katatrace.StopTracing(s.rootCtx)

		return empty, nil
	}
	s.mu.Unlock()

	// Wait for any in-flight sandbox teardown started from wait() to finish
	// before we exit.  The teardown runs without holding s.mu (so it doesn't
	// block the Delete() RPC), so we cannot rely on s.mu above to serialize
	// with it.  Blocking here guarantees the sandbox run directory (watched
	// by kata-monitor) and the CRI state are gone before the shim exits.
	s.teardownWg.Wait()

	span.End()
	katatrace.StopTracing(s.rootCtx)

	s.cancel()

	// Since we only send an shutdown qmp command to qemu when do stopSandbox, and
	// didn't wait until qemu process's exit, thus we'd better to make sure it had
	// exited when shimv2 terminated. Thus here to do the last cleanup of the hypervisor.
	syscall.Kill(int(s.hpid), syscall.SIGKILL)

	// os.Exit() will terminate program immediately, the defer functions won't be executed,
	// so we add defer functions again before os.Exit().
	// Refer to https://pkg.go.dev/os#Exit
	shimLog.WithField("container", r.ID).Debug("Shutdown() end")
	rpcDurationsHistogram.WithLabelValues("shutdown").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))

	os.Exit(0)

	// This will never be called, but this is only there to make sure the
	// program can compile.
	return empty, nil
}

func (s *service) Stats(ctx context.Context, r *taskAPI.StatsRequest) (_ *taskAPI.StatsResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("Stats() start")
	defer shimLog.WithField("container", r.ID).Debug("Stats() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Stats", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("stats").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	c, err := s.getContainer(r.ID)
	if err != nil {
		return nil, err
	}

	if err = s.checkSandboxLive(); err != nil {
		return nil, err
	}

	data, err := marshalMetrics(spanCtx, s, c.id)
	if err != nil {
		return nil, err
	}

	return &taskAPI.StatsResponse{
		Stats: data,
	}, nil
}

// Update a running container
func (s *service) Update(ctx context.Context, r *taskAPI.UpdateTaskRequest) (_ *emptypb.Empty, err error) {
	shimLog.WithField("container", r.ID).Debug("Update() start")
	defer shimLog.WithField("container", r.ID).Debug("Update() end")
	span, spanCtx := katatrace.Trace(s.rootCtx, shimLog, "Update", shimTracingTags)
	defer span.End()

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("update").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	defer s.mu.Unlock()

	var resources *specs.LinuxResources
	v, err := typeurl.UnmarshalAny(r.Resources)
	if err != nil {
		return nil, err
	}
	resources, ok := v.(*specs.LinuxResources)
	if !ok {
		return nil, errgrpc.ToGRPCf(errdefs.ErrInvalidArgument, "Invalid resources type for %s", s.id)
	}

	if err = s.checkSandboxLive(); err != nil {
		return nil, err
	}

	err = s.sandbox.UpdateContainer(spanCtx, r.ID, *resources)
	if err != nil {
		return nil, errgrpc.ToGRPC(err)
	}

	return empty, nil
}

// Wait for a process to exit
func (s *service) Wait(ctx context.Context, r *taskAPI.WaitRequest) (_ *taskAPI.WaitResponse, err error) {
	shimLog.WithField("container", r.ID).Debug("Wait() start")
	defer shimLog.WithField("container", r.ID).Debug("Wait() end")
	span, _ := katatrace.Trace(s.rootCtx, shimLog, "Wait", shimTracingTags)
	defer span.End()

	var ret uint32

	start := time.Now()
	defer func() {
		err = toGRPC(err)
		rpcDurationsHistogram.WithLabelValues("wait").Observe(float64(time.Since(start).Nanoseconds() / int64(time.Millisecond)))
	}()

	s.mu.Lock()
	c, err := s.getContainer(r.ID)
	s.mu.Unlock()

	if err != nil {
		return nil, err
	}

	// wait for container
	if r.ExecID == "" {
		ret = <-c.exitCh

		// refill the exitCh with the container process's exit code in case
		// there were other waits on this process.
		c.exitCh <- ret
	} else { // wait for exec
		execs, err := c.getExec(r.ExecID)
		if err != nil {
			return nil, err
		}
		ret = <-execs.exitCh

		// refill the exitCh with the exec process's exit code in case
		// there were other waits on this process.
		execs.exitCh <- ret
	}

	return &taskAPI.WaitResponse{
		ExitStatus: ret,
		ExitedAt:   timestamppb.New(c.exitTime),
	}, nil
}

func (s *service) processExits() {
	for e := range s.ec {
		s.checkProcesses(e)
	}
}

func (s *service) checkProcesses(e exit) {
	s.mu.Lock()
	defer s.mu.Unlock()

	id := e.execid
	if id == "" {
		id = e.id
	}

	s.sendL(&eventstypes.TaskExit{
		ContainerID: e.id,
		ID:          id,
		Pid:         e.pid,
		ExitStatus:  uint32(e.status),
		ExitedAt:    timestamppb.New(e.timestamp),
	})
}

// checkSandboxLive returns an error once sandbox teardown has begun. The
// caller must hold s.mu.
func (s *service) checkSandboxLive() error {
	if s.tearingDown {
		return errgrpc.ToGRPCf(errdefs.ErrFailedPrecondition, "sandbox %s is being torn down", s.id)
	}
	return nil
}

func (s *service) getContainer(id string) (*container, error) {
	c := s.containers[id]

	if c == nil {
		return nil, errgrpc.ToGRPCf(errdefs.ErrNotFound, "container does not exist %s", id)
	}

	return c, nil
}

func (s *service) getContainerStatus(containerID string) (task.Status, error) {
	cStatus, err := s.sandbox.StatusContainer(containerID)
	if err != nil {
		return task.Status_UNKNOWN, err
	}

	var status task.Status
	switch cStatus.State.State {
	case vctypes.StateReady:
		status = task.Status_CREATED
	case vctypes.StateRunning:
		status = task.Status_RUNNING
	case vctypes.StatePaused:
		status = task.Status_PAUSED
	case vctypes.StateStopped:
		status = task.Status_STOPPED
	}

	return status, nil
}
