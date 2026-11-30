//go:build linux

// Copyright (c) 2018 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/config"
	hv "github.com/kata-containers/kata-containers/src/runtime/pkg/hypervisors"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils/katatrace"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/sparsediff"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/persist/fs"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client"
	models "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client/models"
	ops "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client/operations"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/utils"

	"github.com/blang/semver"
	"github.com/containerd/console"
	"github.com/containerd/fifo"
	httptransport "github.com/go-openapi/runtime/client"
	"github.com/go-openapi/strfmt"
	selinux "github.com/opencontainers/selinux/go-selinux"
	"github.com/pkg/errors"
	"github.com/sirupsen/logrus"
	"golang.org/x/sys/unix"
)

// fcTracingTags defines tags for the trace span
var fcTracingTags = map[string]string{
	"source":    "runtime",
	"package":   "virtcontainers",
	"subsystem": "hypervisor",
	"type":      "firecracker",
}

type vmmState uint8

const (
	notReady vmmState = iota
	cfReady
	vmReady
)

const (
	//fcTimeout is the maximum amount of time in seconds to wait for the VMM to respond
	fcTimeout = 10
	fcSocket  = "firecracker.socket"
	//Name of the files within jailer root
	//Having predefined names helps with Cleanup
	fcKernel             = "vmlinux"
	fcRootfs             = "rootfs"
	fcStopSandboxTimeout = 15
	// This indicates the number of block devices that can be attached to the
	// firecracker guest VM.
	// We attach a pool of placeholder drives before the guest has started, and then
	// patch the replace placeholder drives with drives with actual contents.
	FirecrackerDiskPoolSize  = 8
	defaultHybridVSocketName = "kata.hvsock"

	// This is the first usable vsock context ID. All the vsocks can use the same
	// ID, since it's only used in the guest.
	defaultGuestVSockCID = int64(0x3)

	// This is related to firecracker logging scheme
	fcLogFifo     = "logs.fifo"
	fcMetricsFifo = "metrics.fifo"

	defaultFcConfig = "fcConfig.json"
)

// Specify the minimum version of firecracker supported
var fcMinSupportedVersion = semver.MustParse("0.21.1")
var fcMinMemoryHotplugVersion = semver.MustParse("1.17.0")

var fcKernelParams = []Param{
	// The boot source is the first partition of the first block device added
	{"pci", "off"},
	{"reboot", "k"},
	{"panic", "1"},
	{"iommu", "off"},
	{"net.ifnames", "0"},
	{"random.trust_cpu", "on"},

	// Firecracker doesn't support ACPI
	// Fix kernel error "ACPI BIOS Error (bug)"
	{"acpi", "off"},
}

func (s vmmState) String() string {
	switch s {
	case notReady:
		return "FC not ready"
	case cfReady:
		return "FC configure ready"
	case vmReady:
		return "FC VM ready"
	}

	return ""
}

// FirecrackerInfo contains information related to the hypervisor that we
// want to store on disk
type FirecrackerInfo struct {
	Version string
	PID     int
}

type firecrackerState struct {
	sync.RWMutex
	state vmmState
}

func (s *firecrackerState) set(state vmmState) {
	s.Lock()
	defer s.Unlock()

	s.state = state
}

// firecracker is an Hypervisor interface implementation for the firecracker VMM.
type firecracker struct {
	console console.Console
	ctx     context.Context

	pendingDevices []firecrackerDevice // Devices to be added before the FC VM ready

	firecrackerd *exec.Cmd              //Tracks the firecracker process itself
	fcConfig     *types.FcConfig        // Parameters configured before VM starts
	connection   *client.FirecrackerAPI //Tracks the current active connection

	id               string //Unique ID per pod. Normally maps to the sandbox id
	vmPath           string //All jailed VM assets need to be under this
	chrootBaseDir    string //chroot base for the jailer
	jailerRoot       string
	socketPath       string
	hybridSocketPath string
	netNSPath        string
	uid              string //UID and GID to be used for the VMM
	gid              string
	fcConfigPath     string

	info          FirecrackerInfo
	config        HypervisorConfig
	state         firecrackerState
	memoryHotplug fcMemoryHotplug

	jailed bool //Set to true if jailer is enabled

	// Serialize Load attempts; uncertain outcomes require target-owner cleanup,
	// not another Load into a potentially running VM. Never used for source Save.
	restoreMu             sync.Mutex
	restoreOutcomeUnknown bool
}

type firecrackerDevice struct {
	dev     interface{}
	devType DeviceType
}

// Logger returns a logrus logger appropriate for logging firecracker  messages
func (fc *firecracker) Logger() *logrus.Entry {
	return virtLog.WithField("subsystem", "firecracker")
}

// At some cases, when sandbox id is too long, it will incur error of overlong
// firecracker API unix socket(fc.socketPath).
// In Linux, sun_path could maximumly contains 108 bytes in size.
// (http://man7.org/linux/man-pages/man7/unix.7.html)
func (fc *firecracker) truncateID(id string) string {
	if len(id) > 32 {
		//truncate the id to only leave the size of UUID(128bit).
		return id[:32]
	}

	return id
}

func (fc *firecracker) setConfig(config *HypervisorConfig) error {
	if _, _, err := firecrackerBlockIndexRange(config.BlockDeviceReadOnlySlots, false); err != nil {
		return err
	}
	fc.config = *config

	return nil
}

// CreateVM For firecracker this call only sets the internal structure up.
// The sandbox will be created and started through StartVM().
func (fc *firecracker) CreateVM(ctx context.Context, id string, network Network, hypervisorConfig *HypervisorConfig) error {
	fc.ctx = ctx

	span, _ := katatrace.Trace(ctx, fc.Logger(), "CreateVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	//TODO: Check validity of the hypervisor config provided
	//https://github.com/kata-containers/runtime/issues/1065
	fc.id = fc.truncateID(id)
	fc.state.set(notReady)

	if err := fc.setConfig(hypervisorConfig); err != nil {
		return err
	}

	fc.setPaths(&fc.config)

	// So we need to repopulate this at StartVM where it is valid
	fc.netNSPath = network.NetworkID()

	// Till we create lower privileged kata user run as root
	// https://github.com/kata-containers/runtime/issues/1869
	fc.uid = "0"
	fc.gid = "0"

	fc.fcConfig = &types.FcConfig{}
	fc.fcConfigPath = filepath.Join(fc.vmPath, defaultFcConfig)
	return nil
}

func (fc *firecracker) setPaths(hypervisorConfig *HypervisorConfig) {
	// When running with jailer all resources need to be under
	// a specific location and that location needs to have
	// exec permission (i.e. should not be mounted noexec, e.g. /run, /var/run)
	// Also unix domain socket names have a hard limit
	// #define UNIX_PATH_MAX   108
	// Keep it short and live within the jailer expected paths
	// <chroot_base>/<exec_file_name>/<id>/
	// Also jailer based on the id implicitly sets up cgroups under
	// <cgroups_base>/<exec_file_name>/<id>/
	hypervisorName := filepath.Base(hypervisorConfig.HypervisorPath)
	//fs.RunStoragePath cannot be used as we need exec perms
	fc.chrootBaseDir = filepath.Join("/run", fs.StoragePathSuffix)

	fc.vmPath = filepath.Join(fc.chrootBaseDir, hypervisorName, fc.id)
	fc.jailerRoot = filepath.Join(fc.vmPath, "root") // auto created by jailer

	// Firecracker and jailer automatically creates default API socket under /run
	// with the name of "firecracker.socket"
	fc.socketPath = filepath.Join(fc.jailerRoot, "run", fcSocket)

	fc.hybridSocketPath = filepath.Join(fc.jailerRoot, defaultHybridVSocketName)
}

func (fc *firecracker) newFireClient(ctx context.Context) *client.FirecrackerAPI {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "newFireClient", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()
	httpClient := client.NewHTTPClient(strfmt.NewFormats())

	transport := httptransport.New(client.DefaultHost, client.DefaultBasePath, client.DefaultSchemes)
	transport.SetLogger(fc.Logger())
	transport.SetDebug(fc.Logger().Logger.Level == logrus.DebugLevel)
	transport.Transport = fc.socketTransport()
	httpClient.SetTransport(transport)

	return httpClient
}

func (fc *firecracker) vmRunning(ctx context.Context) bool {
	resp, err := fc.client(ctx).Operations.DescribeInstance(nil)
	if err != nil {
		fc.Logger().WithError(err).Error("getting vm status failed")
		return false
	}
	// The current state of the Firecracker instance (swagger:model InstanceInfo)
	state := *resp.Payload.State

	return state == "Running"
}

func (fc *firecracker) getVersionNumber() (string, error) {
	args := []string{"--version"}
	checkCMD := exec.Command(fc.config.HypervisorPath, args...)

	data, err := checkCMD.Output()
	if err != nil {
		return "", fmt.Errorf("Running checking FC version command failed: %v", err)
	}

	return fc.parseVersion(string(data))
}

func (fc *firecracker) parseVersion(data string) (string, error) {
	// Firecracker versions 0.25 and over contains multiline output on "version" command.
	// So we have to Check it and use first line of output to parse version.
	lines := strings.Split(data, "\n")

	var version string
	fields := strings.Split(lines[0], " ")
	if len(fields) > 1 {
		// The output format of `Firecracker --version` is as follows.
		version = strings.TrimPrefix(strings.TrimSpace(fields[1]), "v")
		return version, nil
	}

	return "", errors.New("getting FC version failed, the output is malformed")
}

func (fc *firecracker) checkVersion(version string) error {
	v, err := semver.Make(version)
	if err != nil {
		return fmt.Errorf("Malformed firecracker version: %v", err)
	}

	if fc.config.VirtioMem && v.LT(fcMinMemoryHotplugVersion) {
		return fmt.Errorf("Firecracker sandbox %q memory-hotplug version check: have %s, require %s or later", fc.id, v, fcMinMemoryHotplugVersion)
	}
	if v.LT(fcMinSupportedVersion) {
		return fmt.Errorf("version %v is not supported. Minimum supported version of firecracker is %v", v.String(), fcMinSupportedVersion.String())
	}

	return nil
}

// waitVMMRunning will wait for timeout seconds for the VMM to be up and running.
func (fc *firecracker) waitVMMRunning(ctx context.Context, timeout int) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "wait VMM to be running", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	if timeout < 0 {
		return fmt.Errorf("Invalid timeout %ds", timeout)
	}

	timeStart := time.Now()
	for {
		if fc.vmRunning(ctx) {
			return nil
		}

		if int(time.Since(timeStart).Seconds()) > timeout {
			return fmt.Errorf("Failed to connect to firecrackerinstance (timeout %ds)", timeout)
		}

		time.Sleep(time.Duration(10) * time.Millisecond)
	}
}

func (fc *firecracker) fcInit(ctx context.Context, timeout int) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcInit", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	var err error
	//FC version set and Check
	if fc.info.Version, err = fc.getVersionNumber(); err != nil {
		return err
	}

	if err := fc.checkVersion(fc.info.Version); err != nil {
		return err
	}

	var cmd *exec.Cmd
	var args []string

	if fc.fcConfigPath, err = fc.fcJailResource(fc.fcConfigPath, defaultFcConfig); err != nil {
		return err
	}

	//https://github.com/firecracker-microvm/firecracker/blob/master/docs/jailer.md#jailer-usage
	//--seccomp-level specifies whether seccomp filters should be installed and how restrictive they should be. Possible values are:
	//0 : disabled.
	//1 : basic filtering. This prohibits syscalls not whitelisted by Firecracker.
	//2 (default): advanced filtering. This adds further checks on some of the parameters of the allowed syscalls.
	if fc.jailed {
		jailedArgs := []string{
			"--id", fc.id,
			"--exec-file", fc.config.HypervisorPath,
			"--uid", "0", //https://github.com/kata-containers/runtime/issues/1869
			"--gid", "0",
			"--chroot-base-dir", fc.chrootBaseDir,
			"--daemonize",
		}
		args = append(args, jailedArgs...)
		if fc.netNSPath != "" {
			args = append(args, "--netns", fc.netNSPath)
		}
		args = append(args, "--", "--config-file", fc.fcConfigPath)

		cmd = exec.Command(fc.config.JailerPath, args...)
	} else {
		args = append(args,
			"--api-sock", fc.socketPath,
			"--config-file", fc.fcConfigPath)
		cmd = exec.Command(fc.config.HypervisorPath, args...)
	}

	if fc.config.Debug {
		cmd.Stderr = fc.console
		cmd.Stdout = fc.console
	}

	fc.Logger().WithField("hypervisor args", args).Debug()
	fc.Logger().WithField("hypervisor cmd", cmd).Debug()

	fc.Logger().Info("Starting VM")
	if err := cmd.Start(); err != nil {
		fc.Logger().WithField("Error starting firecracker", err).Debug()
		return err
	}

	fc.info.PID = cmd.Process.Pid
	fc.firecrackerd = cmd
	fc.connection = fc.newFireClient(ctx)

	if err := fc.waitVMMRunning(ctx, timeout); err != nil {
		fc.Logger().WithField("fcInit failed:", err).Debug()
		return err
	}

	return fc.updateJailedFirecrackerPID()
}

// updateJailedFirecrackerPID replaces the short-lived jailer PID with the
// Firecracker PID written in the fresh jail root. Falling back to the jailer
// PID would leave the microVM orphaned during cleanup.
func (fc *firecracker) updateJailedFirecrackerPID() error {
	if fc.config.JailerPath == "" {
		return nil
	}

	pid, err := fc.readJailedFirecrackerPID()
	if err != nil {
		deadline := time.Now().Add(5 * time.Second)
		for time.Now().Before(deadline) {
			time.Sleep(50 * time.Millisecond)
			pid, err = fc.readJailedFirecrackerPID()
			if err == nil {
				break
			}
		}
	}
	if err != nil {
		return fmt.Errorf("unable to determine firecracker PID from jailer root: %w", err)
	}

	fc.info.PID = pid
	return nil
}

// StartVMForRestore creates a fresh Firecracker process that is API-ready but
// has not booted a guest, stages snapshot inputs into its jail when necessary,
// and leaves it ready for RestoreVM. It must not reuse StartVM: that method
// starts Firecracker with --config-file, which boots the guest.
func (fc *firecracker) StartVMForRestore(ctx context.Context, timeout int, memoryPath, devicesStatePath string) (err error) {
	if fc.config.VirtioMem {
		return fc.memoryHotplugSnapshotError()
	}
	span, _ := katatrace.Trace(ctx, fc.Logger(), "StartVMForRestore", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	fc.state.RLock()
	state := fc.state.state
	fc.state.RUnlock()
	if state != notReady {
		return fmt.Errorf("firecracker restore target is not fresh: %s", state)
	}
	if memoryPath == "" || devicesStatePath == "" {
		return fmt.Errorf("missing Firecracker restore snapshot paths")
	}

	fc.config.MemoryPath = memoryPath
	fc.config.DevicesStatePath = devicesStatePath

	if err := fc.prepareRestoreTarget(ctx); err != nil {
		return err
	}

	defer func() {
		if err == nil {
			return
		}
		if fc.info.PID != 0 {
			_ = fc.fcEnd(ctx, false)
		}
		fc.cleanupJail(ctx)
	}()

	if err := fc.stageRestoreRootfs(ctx); err != nil {
		return err
	}
	if err := fc.stageRestoreDriveLayout(ctx); err != nil {
		return err
	}

	if err := fc.launchRestoreTarget(ctx, timeout); err != nil {
		return err
	}
	// LoadSnapshot restores the machine configuration, including the source
	// CPU template. Configuring boot resources here makes Firecracker reject it.
	if err := fc.stageRestoreSnapshot(); err != nil {
		return err
	}

	fc.state.set(cfReady)
	return nil
}

func (fc *firecracker) prepareRestoreTarget(ctx context.Context) error {
	if err := os.MkdirAll(filepath.Join(fc.jailerRoot, "run"), DirMode); err != nil {
		return err
	}

	if fc.config.JailerPath == "" {
		return nil
	}

	fc.jailed = true
	return fc.fcRemountJailerRootWithExec()
}

// stageRestoreRootfs recreates the jailed rootfs binding referenced by the
// snapshot state. Restore bypasses normal configuration because it must load
// into an unbooted VMM, so it has to stage this backing file explicitly.
func (fc *firecracker) stageRestoreRootfs(ctx context.Context) error {
	rootfsPath, _, err := fc.config.ImageOrInitrdAssetPath()
	if err != nil {
		return fmt.Errorf("resolve Firecracker restore rootfs: %w", err)
	}

	if _, err := fc.fcJailResource(rootfsPath, fcRootfs); err != nil {
		return fmt.Errorf("stage Firecracker restore rootfs: %w", err)
	}

	return nil
}

// stageRestoreDriveLayout recreates the placeholder drive files that
// Firecracker records by jailed path in the snapshot state. The normal start
// path creates this pool before booting; restore bypasses that path because it
// must load into an unbooted VMM.
func (fc *firecracker) stageRestoreDriveLayout(ctx context.Context) error {
	if err := fc.createDiskPool(ctx); err != nil {
		return err
	}
	return fc.stageRestoreRootfsDiffs()
}

// stageRestoreRootfsDiffs replaces jailed drive placeholders with the exported
// writable rootfs images. The snapshot state references every pool slot by
// jailed path; the exported image must land on exactly the slot it was
// captured from, so a diff without a valid pool slot is an error rather than
// a silently restored empty drive.
func (fc *firecracker) stageRestoreRootfsDiffs() error {
	for _, diff := range fc.config.RestoreRootfsDiffs {
		driveID := diff.BlockDriveID
		if driveID == "" {
			// Slot is the drive-N name; BlockDriveID is the authoritative
			// binding recorded at checkpoint time.
			driveID = diff.Slot
		}
		if !validFcDriveID(driveID) {
			return fmt.Errorf("invalid rootfs diff drive slot %q", diff.BlockDriveID)
		}
		// The jailed path is the placeholder created by createDiskPool; the
		// host-side file lives under the jailer root with the same name.
		// The exported image is a sparse regular file: apparent size is the
		// full multi-GB drive, allocated extents are tens of MB. Prefer an O(1)
		// clone onto the jail drive's sibling path on the filesystem's top-level
		// mount (the jail is often a bind mount, across which FICLONE fails with
		// EXDEV); fall back to copying only the data extents (SEEK_DATA) rather
		// than walking every block, which dominates restore staging time.
		dst := filepath.Join(fc.jailerRoot, driveID)
		copied, cloned, err := sparsediff.StageOrCopy(diff.ImagePath, dst)
		if err != nil {
			return fmt.Errorf("stage rootfs diff %s to %s: %w", diff.ImagePath, dst, err)
		}
		fc.Logger().WithFields(logrus.Fields{
			"drive":        driveID,
			"rootfs_diff":  diff.ImagePath,
			"copied_bytes": copied,
			"cloned":       cloned,
		}).Info("staged Firecracker restore rootfs diff")
	}
	return nil
}

// validFcDriveID reports whether id names one of the fcDiskPoolSize drive
// placeholders (drive_0 .. drive_<N-1>).
func validFcDriveID(id string) bool {
	if !strings.HasPrefix(id, "drive_") {
		return false
	}
	n, err := strconv.Atoi(strings.TrimPrefix(id, "drive_"))
	return err == nil && n >= 0 && n < fcDiskPoolSize
}

func (fc *firecracker) launchRestoreTarget(ctx context.Context, timeout int) error {
	var cmd *exec.Cmd
	var args []string

	if fc.jailed {
		args = []string{
			"--id", fc.id,
			"--exec-file", fc.config.HypervisorPath,
			"--uid", fc.uid,
			"--gid", fc.gid,
			"--chroot-base-dir", fc.chrootBaseDir,
			"--daemonize",
		}
		if fc.netNSPath != "" {
			args = append(args, "--netns", fc.netNSPath)
		}
		args = append(args, "--", "--api-sock", filepath.Join("/run", fcSocket))
		cmd = exec.Command(fc.config.JailerPath, args...)
	} else {
		args = []string{"--api-sock", fc.socketPath}
		cmd = exec.Command(fc.config.HypervisorPath, args...)
	}

	if fc.config.Debug {
		cmd.Stderr = fc.console
		cmd.Stdout = fc.console
	}

	if !fc.config.DisableSeLinux {
		if err := selinux.SetExecLabel(fc.config.SELinuxProcessLabel); err != nil {
			return err
		}
		defer selinux.SetExecLabel("")
	}

	fc.Logger().WithField("hypervisor args", args).Debug()
	fc.Logger().Info("Starting Firecracker restore target")
	if err := cmd.Start(); err != nil {
		return err
	}

	fc.info.PID = cmd.Process.Pid
	fc.firecrackerd = cmd
	fc.connection = fc.newFireClient(ctx)
	if err := fc.waitVMMReady(ctx, timeout); err != nil {
		return err
	}

	return fc.updateJailedFirecrackerPID()
}

func (fc *firecracker) waitVMMReady(ctx context.Context, timeout int) error {
	if timeout < 0 {
		return fmt.Errorf("Invalid timeout %ds", timeout)
	}

	deadline := time.Now().Add(time.Duration(timeout) * time.Second)
	for time.Now().Before(deadline) {
		resp, err := fc.client(ctx).Operations.DescribeInstance(nil)
		if err == nil && resp.Payload != nil && resp.Payload.State != nil && *resp.Payload.State == "Not started" {
			return nil
		}
		time.Sleep(10 * time.Millisecond)
	}

	return fmt.Errorf("failed to connect to unbooted Firecracker restore target (timeout %ds)", timeout)
}

func (fc *firecracker) stageRestoreSnapshot() error {
	if !fc.jailed {
		return fc.verifyRestoreSnapshotFiles(fc.config.MemoryPath, fc.config.DevicesStatePath)
	}

	memoryTarget, _, stateTarget, _, err := fc.fcSnapshotPaths()
	if err != nil {
		return err
	}
	if err := fc.copyRestoreSnapshotFile(fc.config.MemoryPath, memoryTarget); err != nil {
		return err
	}
	return fc.copyRestoreSnapshotFile(fc.config.DevicesStatePath, stateTarget)
}

func (fc *firecracker) verifyRestoreSnapshotFiles(paths ...string) error {
	for _, snapshotPath := range paths {
		if _, err := os.Stat(snapshotPath); err != nil {
			return fmt.Errorf("restore snapshot file %s unavailable: %w", snapshotPath, err)
		}
	}
	return nil
}

func (fc *firecracker) copyRestoreSnapshotFile(source, destination string) error {
	if err := fc.verifyRestoreSnapshotFiles(source); err != nil {
		return err
	}
	if filepath.Clean(source) == filepath.Clean(destination) {
		return nil
	}

	input, err := os.Open(source)
	if err != nil {
		return fmt.Errorf("open restore snapshot file %s: %w", source, err)
	}
	defer input.Close()

	output, err := os.OpenFile(destination, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0640)
	if err != nil {
		return fmt.Errorf("create jailed restore snapshot file %s: %w", destination, err)
	}
	defer output.Close()

	if _, err := io.Copy(output, input); err != nil {
		return fmt.Errorf("stage restore snapshot file %s: %w", source, err)
	}
	if err := output.Sync(); err != nil {
		return fmt.Errorf("sync jailed restore snapshot file %s: %w", destination, err)
	}
	return nil
}

// readJailedFirecrackerPID returns the PID firecracker writes to
// <jailerRoot>/firecracker.pid after the jailer's fork+exec.
func (fc *firecracker) readJailedFirecrackerPID() (int, error) {
	pidFile := filepath.Join(fc.jailerRoot, "firecracker.pid")
	data, err := os.ReadFile(pidFile)
	if err != nil {
		return 0, fmt.Errorf("read %s: %w", pidFile, err)
	}
	pid, err := strconv.Atoi(strings.TrimSpace(string(data)))
	if err != nil {
		return 0, fmt.Errorf("parse %s: %w", pidFile, err)
	}
	if pid <= 0 {
		return 0, fmt.Errorf("invalid pid %d in %s", pid, pidFile)
	}
	return pid, nil
}

func (fc *firecracker) fcEnd(ctx context.Context, waitOnly bool) (err error) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcEnd", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	fc.Logger().Info("Stopping firecracker VM")

	defer func() {
		if err != nil {
			fc.Logger().Info("fcEnd failed")
		} else {
			fc.Logger().Info("Firecracker VM stopped")
		}
	}()

	pid := fc.info.PID

	shutdownSignal := syscall.SIGTERM

	if waitOnly {
		// NOP
		shutdownSignal = syscall.Signal(0)
	}

	// Wait for the VM process to terminate
	return utils.WaitLocalProcess(pid, fcStopSandboxTimeout, shutdownSignal, fc.Logger())
}

func (fc *firecracker) client(ctx context.Context) *client.FirecrackerAPI {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "client", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	if fc.connection == nil {
		fc.connection = fc.newFireClient(ctx)
	}

	return fc.connection
}

func (fc *firecracker) createJailedDrive(name string) (string, error) {
	// Don't bind mount the resource, just create a raw file
	// that can be bind-mounted later
	r := filepath.Join(fc.jailerRoot, name)
	f, err := os.Create(r)
	if err != nil {
		return "", err
	}
	f.Close()

	if fc.jailed {
		// use path relative to the jail
		r = filepath.Join("/", name)
	}

	return r, nil
}

// when running with jailer, firecracker binary will firstly be copied into fc.jailerRoot,
// and then being executed there. Therefore we need to ensure fc.JailerRoot has exec permissions.
func (fc *firecracker) fcRemountJailerRootWithExec() error {
	if err := bindMount(context.Background(), fc.jailerRoot, fc.jailerRoot, false, "shared"); err != nil {
		fc.Logger().WithField("JailerRoot", fc.jailerRoot).Errorf("bindMount failed: %v", err)
		return err
	}

	// /run is normally mounted with rw, nosuid(MS_NOSUID), relatime(MS_RELATIME), noexec(MS_NOEXEC).
	// we re-mount jailerRoot to deliberately leave out MS_NOEXEC.
	if err := remount(context.Background(), syscall.MS_NOSUID|syscall.MS_RELATIME, fc.jailerRoot); err != nil {
		fc.Logger().WithField("JailerRoot", fc.jailerRoot).Errorf("Re-mount failed: %v", err)
		return err
	}

	return nil
}

func (fc *firecracker) fcJailResource(src, dst string) (string, error) {
	if src == "" || dst == "" {
		return "", fmt.Errorf("fcJailResource: invalid jail locations: src:%v, dst:%v",
			src, dst)
	}
	jailedLocation := filepath.Join(fc.jailerRoot, dst)
	if err := bindMount(context.Background(), src, jailedLocation, false, "slave"); err != nil {
		fc.Logger().WithField("bindMount failed", err).Error()
		return "", err
	}

	if !fc.jailed {
		return jailedLocation, nil
	}

	// This is the path within the jailed root
	absPath := filepath.Join("/", dst)
	return absPath, nil
}

func (fc *firecracker) fcSetBootSource(ctx context.Context, path, params string) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcSetBootSource", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()
	fc.Logger().WithFields(logrus.Fields{"kernel-path": path,
		"kernel-params": params}).Debug("fcSetBootSource")

	kernelPath, err := fc.fcJailResource(path, fcKernel)
	if err != nil {
		return err
	}

	src := &models.BootSource{
		KernelImagePath: &kernelPath,
		BootArgs:        params,
	}

	fc.fcConfig.BootSource = src

	return nil
}

func (fc *firecracker) fcSetVMRootfs(ctx context.Context, path string) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcSetVMRootfs", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	jailedRootfs, err := fc.fcJailResource(path, fcRootfs)
	if err != nil {
		return err
	}

	driveID := "rootfs"
	isReadOnly := true
	//Add it as a regular block device
	//This allows us to use a partitoned root block device
	isRootDevice := false
	// This is the path within the jailed root
	drive := &models.Drive{
		DriveID:      &driveID,
		IsReadOnly:   &isReadOnly,
		IsRootDevice: &isRootDevice,
		PathOnHost:   &jailedRootfs,
	}

	fc.fcConfig.Drives = append(fc.fcConfig.Drives, drive)

	return nil
}

func (fc *firecracker) fcSetVMBaseConfig(ctx context.Context, mem int64, vcpus int64, smtEnabled bool, cpuTemplate string) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcSetVMBaseConfig", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()
	fc.Logger().WithFields(logrus.Fields{"mem": mem,
		"vcpus":       vcpus,
		"smtEnabled":  smtEnabled,
		"cpuTemplate": cpuTemplate}).Debug("fcSetVMBaseConfig")

	cfg := &models.MachineConfiguration{
		Smt:        &smtEnabled,
		MemSizeMib: &mem,
		VcpuCount:  &vcpus,
	}
	if cpuTemplate != "" {
		template := models.CPUTemplate(cpuTemplate)
		if err := template.Validate(strfmt.Default); err != nil {
			return fmt.Errorf("invalid Firecracker CPU template %q: %w", cpuTemplate, err)
		}
		cfg.CPUTemplate = &template
	}

	if fc.config.VirtioMem {
		if mem <= 0 || uint64(mem) > uint64(^uint32(0)) {
			return fmt.Errorf("Firecracker sandbox %q memory-hotplug configuration: invalid boot memory %d MiB", fc.id, mem)
		}
		region, err := fc.memoryHotplugRegion(uint32(mem))
		if err != nil {
			return err
		}
		fc.fcConfig.MemoryHotplug = &models.MemoryHotplugConfig{TotalSizeMiB: region}
	}
	fc.fcConfig.MachineConfig = cfg
	return nil
}

func (fc *firecracker) fcSetLogger(ctx context.Context) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcSetLogger", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	fcLogLevel := "Error"
	if fc.config.Debug {
		fcLogLevel = "Debug"
	}

	// listen to log fifo file and transfer error info
	jailedLogFifo, err := fc.fcListenToFifo(fcLogFifo, nil)
	if err != nil {
		return fmt.Errorf("Failed setting log: %s", err)
	}

	fc.fcConfig.Logger = &models.Logger{
		Level:   &fcLogLevel,
		LogPath: &jailedLogFifo,
	}

	return err
}

func (fc *firecracker) fcSetMetrics(ctx context.Context) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcSetMetrics", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	// listen to metrics file and transfer error info
	jailedMetricsFifo, err := fc.fcListenToFifo(fcMetricsFifo, fc.updateMetrics)
	if err != nil {
		return fmt.Errorf("Failed setting log: %s", err)
	}

	fc.fcConfig.Metrics = &models.Metrics{
		MetricsPath: &jailedMetricsFifo,
	}

	return err
}

func (fc *firecracker) updateMetrics(line string) {
	var fm FirecrackerMetrics
	if err := json.Unmarshal([]byte(line), &fm); err != nil {
		fc.Logger().WithError(err).WithField("data", line).Error("failed to unmarshal fc metrics")
		return
	}
	updateFirecrackerMetrics(&fm)
}

type fifoConsumer func(string)

func (fc *firecracker) fcListenToFifo(fifoName string, consumer fifoConsumer) (string, error) {
	fcFifoPath := filepath.Join(fc.vmPath, fifoName)
	fcFifo, err := fifo.OpenFifo(context.Background(), fcFifoPath, syscall.O_CREAT|syscall.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		return "", fmt.Errorf("Failed to open/create fifo file %s", err)
	}

	jailedFifoPath, err := fc.fcJailResource(fcFifoPath, fifoName)
	if err != nil {
		return "", err
	}

	go func() {
		scanner := bufio.NewScanner(fcFifo)
		for scanner.Scan() {
			if consumer != nil {
				consumer(scanner.Text())
			} else {
				fc.Logger().WithFields(logrus.Fields{
					"fifoName": fifoName,
					"contents": scanner.Text()}).Debug("read firecracker fifo")
			}
		}

		if err := scanner.Err(); err != nil {
			fc.Logger().WithError(err).Errorf("Failed reading firecracker fifo file")
		}

		if err := fcFifo.Close(); err != nil {
			fc.Logger().WithError(err).Errorf("Failed closing firecracker fifo file")
		}
	}()

	return jailedFifoPath, nil
}

func (fc *firecracker) fcInitConfiguration(ctx context.Context) (err error) {
	if err := fc.fcSetVMBaseConfig(ctx, int64(fc.config.MemorySize),
		int64(fc.config.NumVCPUs()), false, fc.config.CPUTemplate); err != nil {
		return err
	}

	// Firecracker API socket(firecracker.socket) is automatically created
	// under /run dir.
	err = os.MkdirAll(filepath.Join(fc.jailerRoot, "run"), DirMode)
	if err != nil {
		return err
	}
	defer func() {
		if err != nil {
			if err := os.RemoveAll(fc.vmPath); err != nil {
				fc.Logger().WithError(err).Error("Fail to clean up vm directory")
			}
		}
	}()

	if fc.config.JailerPath != "" {
		fc.jailed = true
		if err := fc.fcRemountJailerRootWithExec(); err != nil {
			return err
		}
	}

	kernelPath, err := fc.config.KernelAssetPath()
	if err != nil {
		return err
	}

	params, err := GetKernelRootParams(
		fc.config.RootfsType,
		true,
		false,
		fc.config.KernelVerityParams,
	)
	if err != nil {
		return err
	}
	fcKernelParams = append(params, fcKernelParams...)
	if fc.config.Debug {
		fcKernelParams = append(fcKernelParams, Param{"console", "ttyS0"})
	} else {
		fcKernelParams = append(fcKernelParams, []Param{
			{"8250.nr_uarts", "0"},
			// Tell agent where to send the logs
			{"agent.log_vport", fmt.Sprintf("%d", vSockLogsPort)},
		}...)
	}

	kernelParams := append(fc.config.KernelParams, fcKernelParams...)
	strParams := SerializeParams(kernelParams, "=")
	formattedParams := strings.Join(strParams, " ")
	if err := fc.fcSetBootSource(ctx, kernelPath, formattedParams); err != nil {
		return err
	}

	assetPath, _, err := fc.config.ImageOrInitrdAssetPath()
	if err != nil {
		return err
	}

	if err := fc.fcSetVMRootfs(ctx, assetPath); err != nil {
		return err
	}

	if err := fc.createDiskPool(ctx); err != nil {
		return err
	}

	if err := fc.fcSetLogger(ctx); err != nil {
		return err
	}

	if err := fc.fcSetMetrics(ctx); err != nil {
		return err
	}

	fc.state.set(cfReady)
	for _, d := range fc.pendingDevices {
		if err := fc.AddDevice(ctx, d.dev, d.devType); err != nil {
			return err
		}
	}

	// register firecracker specificed metrics
	registerFirecrackerMetrics()

	return nil
}

// StartVM will start the hypervisor for the given sandbox.
// In the context of firecracker, this will start the hypervisor,
// for configuration, but not yet start the actual virtual machine
func (fc *firecracker) StartVM(ctx context.Context, timeout int) error {
	if fc.config.VirtioMem && (fc.config.BootFromTemplate || fc.config.BootToBeTemplate) {
		return fc.memoryHotplugSnapshotError()
	}
	span, _ := katatrace.Trace(ctx, fc.Logger(), "StartVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	if err := fc.fcInitConfiguration(ctx); err != nil {
		return err
	}

	data, errJSON := json.MarshalIndent(fc.fcConfig, "", "\t")
	if errJSON != nil {
		return errJSON
	}

	if err := os.WriteFile(fc.fcConfigPath, data, 0640); err != nil {
		return err
	}

	var err error
	defer func() {
		if err != nil {
			fc.fcEnd(ctx, false)
		}
	}()

	// This needs to be done as late as possible, since all processes that
	// are executed by kata-runtime after this call, run with the SELinux
	// label. If these processes require privileged, we do not want to run
	// them under confinement.
	if !fc.config.DisableSeLinux {

		if err := selinux.SetExecLabel(fc.config.SELinuxProcessLabel); err != nil {
			return err
		}
		defer selinux.SetExecLabel("")
	}

	err = fc.fcInit(ctx, fcTimeout)
	if err != nil {
		if fc.config.VirtioMem {
			return fmt.Errorf("Firecracker sandbox %q (version %q) startup for memory-hotplug: %w", fc.id, fc.info.Version, err)
		}
		return err
	}
	if fc.config.VirtioMem {
		err = fc.checkMemoryHotplug(ctx)
		if err != nil {
			return fmt.Errorf("Firecracker sandbox %q (version %s) startup memory-hotplug capability check: require Firecracker %s or later with usable /hotplug/memory: %w", fc.id, fc.info.Version, fcMinMemoryHotplugVersion, err)
		}
	}

	// make sure 'others' don't have access to this socket
	err = os.Chmod(fc.hybridSocketPath, 0640)
	if err != nil {
		return fmt.Errorf("Could not change socket permissions: %v", err)
	}

	fc.state.set(vmReady)
	return nil
}

func fcDriveIndexToID(i int) string {
	return "drive_" + strconv.Itoa(i)
}

func (fc *firecracker) createDiskPool(ctx context.Context) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "createDiskPool", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	if _, _, err := firecrackerBlockIndexRange(fc.config.BlockDeviceReadOnlySlots, false); err != nil {
		return err
	}
	for i := 0; i < FirecrackerDiskPoolSize; i++ {
		driveID := fcDriveIndexToID(i)
		isReadOnly := i >= FirecrackerDiskPoolSize-int(fc.config.BlockDeviceReadOnlySlots)
		isRootDevice := false

		// Create a temporary file as a placeholder backend for the drive
		jailedDrive, err := fc.createJailedDrive(driveID)
		if err != nil {
			return err
		}

		drive := &models.Drive{
			DriveID:      &driveID,
			IsReadOnly:   &isReadOnly,
			IsRootDevice: &isRootDevice,
			PathOnHost:   &jailedDrive,
		}

		if fc.config.BlockDeviceCacheSet {
			var cacheOption string
			if fc.config.BlockDeviceCacheNoflush {
				cacheOption = models.DriveCacheTypeUnsafe
			} else {
				cacheOption = models.DriveCacheTypeWriteback
			}

			drive.CacheType = &cacheOption
		}

		fc.fcConfig.Drives = append(fc.fcConfig.Drives, drive)
	}

	return nil
}

func (fc *firecracker) umountResource(jailedPath string) {
	hostPath := filepath.Join(fc.jailerRoot, jailedPath)
	fc.Logger().WithField("resource", hostPath).Debug("Unmounting resource")
	err := syscall.Unmount(hostPath, syscall.MNT_DETACH)
	if err != nil {
		fc.Logger().WithError(err).Error("Failed to umount resource")
	}
}

// cleanup all jail artifacts
func (fc *firecracker) cleanupJail(ctx context.Context) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "cleanupJail", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	fc.umountResource(fcKernel)
	fc.umountResource(fcRootfs)
	fc.umountResource(fcLogFifo)
	fc.umountResource(fcMetricsFifo)
	fc.umountResource(defaultFcConfig)
	// if running with jailer, we also need to umount fc.jailerRoot
	if fc.config.JailerPath != "" {
		if err := syscall.Unmount(fc.jailerRoot, syscall.MNT_DETACH); err != nil {
			fc.Logger().WithField("JailerRoot", fc.jailerRoot).WithError(err).Error("Failed to umount")
		}
	}

	fc.Logger().WithField("cleaningJail", fc.vmPath).Info()
	if err := os.RemoveAll(fc.vmPath); err != nil {
		fc.Logger().WithField("cleanupJail failed", err).Error()
	}
}

// StopVM will stop the Sandbox's VM.
func (fc *firecracker) StopVM(ctx context.Context, waitOnly bool) (err error) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "StopVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	return fc.fcEnd(ctx, waitOnly)
}

// fcPatchVMState transitions the microVM between the Paused and Resumed states
// through the Firecracker PATCH /vm API.
func (fc *firecracker) fcPatchVMState(ctx context.Context, state string) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcPatchVMState", fcTracingTags, map[string]string{"sandbox_id": fc.id, "state": state})
	defer span.End()

	ctx, cancel := context.WithTimeout(ctx, time.Duration(fcTimeout)*time.Second)
	defer cancel()

	params := ops.NewPatchVMParamsWithContext(ctx).
		WithBody(&models.VM{State: &state})

	phase := "vm-resume" // VMM resume is NOT agent workload thaw.
	if state == models.VMStatePaused {
		phase = "pause"
	}
	fc.Logger().WithField("phase", phase).Info("Snapshot VM transition started")
	if _, err := fc.client(ctx).Operations.PatchVM(params); err != nil {
		fc.Logger().WithFields(logrus.Fields{"phase": phase, "state": state, "outcome": "FAILED"}).Error("Failed to patch VM state")
		return err
	}

	fc.Logger().WithFields(logrus.Fields{"phase": phase, "state": state, "outcome": "CONFIRMED"}).Info("VM state patched")
	return nil
}

// PauseVM pauses the microVM by asking Firecracker to transition to the Paused
// state. Must be called before SaveVM: Firecracker only creates snapshots of a
// paused microVM.
func (fc *firecracker) PauseVM(ctx context.Context) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "PauseVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	return fc.fcPatchVMState(ctx, models.VMStatePaused)
}

// fcSnapshotPaths resolves the host-side and jailed paths used as snapshot
// destinations. The caller-supplied MemoryPath / DevicesStatePath follow the
// same template conventions as the QEMU and CLH backends.
func (fc *firecracker) fcSnapshotPaths() (memHost, memJailed, stateHost, stateJailed string, err error) {
	if fc.config.MemoryPath == "" || fc.config.DevicesStatePath == "" {
		return "", "", "", "", fmt.Errorf(
			"Missing MemoryPath/DevicesStatePath for firecracker snapshot (sandbox %s)", fc.id)
	}

	memHost = fc.config.MemoryPath
	stateHost = fc.config.DevicesStatePath

	if !fc.jailed {
		return memHost, memHost, stateHost, stateHost, nil
	}

	// With the jailer in use the snapshot files must live inside the jail
	// root, and the API must be given paths relative to that chroot. The
	// host keeps accessing them through fc.jailerRoot.
	memJailed = filepath.Join("/", filepath.Base(memHost))
	stateJailed = filepath.Join("/", filepath.Base(stateHost))
	memHost = filepath.Join(fc.jailerRoot, filepath.Base(memHost))
	stateHost = filepath.Join(fc.jailerRoot, filepath.Base(stateHost))

	return memHost, memJailed, stateHost, stateJailed, nil
}

// fcPrepareSnapshotFile creates (or reuses) the destination file for a
// Firecracker snapshot and preallocates it: the memory file must be sized to
// the full guest memory for mmio-backed snapshot writes to succeed.
func (fc *firecracker) fcPrepareSnapshotFile(hostPath string, sizeBytes int64) error {
	f, err := os.OpenFile(hostPath, os.O_CREATE|os.O_WRONLY, 0640)
	if err != nil {
		return fmt.Errorf("create snapshot file %s: %w", hostPath, err)
	}
	defer f.Close()

	if sizeBytes > 0 {
		st, err := f.Stat()
		if err != nil {
			return fmt.Errorf("stat snapshot file %s: %w", hostPath, err)
		}
		if st.Size() < sizeBytes {
			if err := unix.Fallocate(int(f.Fd()), 0, 0, sizeBytes); err != nil {
				return fmt.Errorf("fallocate snapshot file %s (%d bytes): %w", hostPath, sizeBytes, err)
			}
		}
	}
	return nil
}

// SaveVM saves the microVM memory and device state to the files configured
// through MemoryPath and DevicesStatePath. The VM must already be paused
// (PauseVM) when this is called, as Firecracker refuses to snapshot a running
// microVM.
func (fc *firecracker) SaveVM() error {
	if fc.config.VirtioMem {
		return fc.memoryHotplugSnapshotError()
	}
	span, _ := katatrace.Trace(context.Background(), fc.Logger(), "SaveVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	memHost, memJailed, stateHost, stateJailed, err := fc.fcSnapshotPaths()
	if err != nil {
		return err
	}

	// Firecracker requires the destination files to exist before the
	// snapshot is taken; the memory file additionally has to be sized to
	// the guest memory.
	memoryBytes := int64(fc.config.MemorySize) * 1024 * 1024
	if err := fc.fcPrepareSnapshotFile(memHost, memoryBytes); err != nil {
		return err
	}
	if err := fc.fcPrepareSnapshotFile(stateHost, 0); err != nil {
		return err
	}

	params := ops.NewCreateSnapshotParams().WithBody(&models.SnapshotCreateParams{
		MemFilePath:  &memJailed,
		SnapshotPath: &stateJailed,
		SnapshotType: models.SnapshotCreateParamsSnapshotTypeFull,
	})

	fc.Logger().WithField("phase", "save").Info("Snapshot operation started")
	if _, err := fc.client(context.Background()).Operations.CreateSnapshot(params); err != nil {
		fc.Logger().WithFields(logrus.Fields{"phase": "save", "outcome": "FAILED"}).Error("Failed to create VM snapshot")
		return err
	}

	// Expose the concrete host paths selected by the jailer. The configured
	// paths are templates for VM setup, but the checkpoint writer must archive
	// the files Firecracker actually created under the jail root.
	fc.config.MemoryPath = memHost
	fc.config.DevicesStatePath = stateHost

	// API confirmation alone does not prove all external disks flushed or were
	// captured in the paused window. That belongs to the future disk coordinator.
	fc.Logger().WithFields(logrus.Fields{"phase": "save", "outcome": "API_CONFIRMED"}).Info("VM snapshot created")
	return nil
}

// ResumeVM resumes a paused microVM by asking Firecracker to transition back to
// the Resumed state.
func (fc *firecracker) ResumeVM(ctx context.Context) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "ResumeVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	return fc.fcPatchVMState(ctx, models.VMStateResumed)
}

func (fc *firecracker) restoreNetworkOverrides() ([]*models.NetworkOverride, []*os.File, error) {
	var overrides []*models.NetworkOverride
	var fds []*os.File
	for _, device := range fc.pendingDevices {
		if device.devType != NetDev {
			continue
		}
		endpoint, ok := device.dev.(Endpoint)
		if !ok || endpoint == nil {
			return nil, nil, fmt.Errorf("invalid network device %T", device.dev)
		}
		value := reflect.ValueOf(endpoint)
		if value.Kind() == reflect.Ptr && value.IsNil() {
			return nil, nil, fmt.Errorf("nil network endpoint %T", device.dev)
		}
		pair := endpoint.NetworkPair()
		if pair == nil {
			return nil, nil, fmt.Errorf("endpoint %s has no network pair", endpoint.Type())
		}
		// Firecracker reopens the interface via /dev/net/tun, not /dev/tapN.
		if pair.NetInterworkingModel == NetXConnectMacVtapModel {
			return nil, nil, fmt.Errorf("endpoint %q: Firecracker snapshot restore does not support macvtap", endpoint.Name())
		}
		ifaceID := endpoint.Name()
		tapName := pair.TAPIface.Name
		overrides = append(overrides, &models.NetworkOverride{
			IfaceID:     &ifaceID,
			HostDevName: &tapName,
		})
		fds = append(fds, pair.VMFds...)
	}
	if err := models.ValidateNetworkOverrides(overrides, strfmt.Default); err != nil {
		return nil, nil, err
	}
	return overrides, fds, nil
}

func closeRestoreNetworkFds(fds []*os.File) error {
	var firstErr error
	for _, fd := range fds {
		if fd == nil {
			continue
		}
		if err := fd.Close(); err != nil && !errors.Is(err, os.ErrClosed) && firstErr == nil {
			firstErr = err
		}
	}
	return firstErr
}

// RestoreVM loads a microVM snapshot (memory + device state previously written
// by SaveVM) into a fresh, API-ready Firecracker process. Snapshot loading
// replaces the complete machine state, so it must never be attempted after a
// normal guest boot. Paths are resolved with the same jailed-path mapping as
// SaveVM, so snapshot files staged into a target jail are visible to the API.
func (fc *firecracker) RestoreVM(ctx context.Context, resume bool) error {
	if fc.config.VirtioMem {
		return fc.memoryHotplugSnapshotError()
	}
	span, _ := katatrace.Trace(ctx, fc.Logger(), "RestoreVM", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	fc.restoreMu.Lock()
	defer fc.restoreMu.Unlock()
	if fc.restoreOutcomeUnknown {
		return &SnapshotPhaseError{Phase: "load", Outcome: SnapshotOutcomeUnknown}
	}
	fc.state.RLock()
	state := fc.state.state
	fc.state.RUnlock()
	if state != cfReady {
		return fmt.Errorf("LOCAL_VALIDATION: firecracker restore target must be API-ready and unbooted, got %s", state)
	}

	memHost, memJailed, stateHost, stateJailed, err := fc.fcSnapshotPaths()
	if err != nil {
		return &SnapshotPhaseError{Phase: "load", Outcome: SnapshotLocalValidation, cause: err}
	}

	// Both files must exist on the host side before asking Firecracker to
	// read them through its jail.
	for _, p := range []string{memHost, stateHost} {
		if _, err := os.Stat(p); err != nil {
			return &SnapshotPhaseError{Phase: "load", Outcome: SnapshotLocalValidation, cause: err}
		}
	}

	overrides, fds, err := fc.restoreNetworkOverrides()
	if err != nil {
		return &SnapshotPhaseError{Phase: "load", Outcome: SnapshotLocalValidation, cause: err}
	}

	ctx, cancel := context.WithTimeout(ctx, time.Duration(fcTimeout)*time.Second)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return &SnapshotPhaseError{Phase: "load", Outcome: SnapshotNotSent, cause: err}
	}
	// Firecracker opens the persistent TAPs by name. Release Kata's
	// creation FDs after validation so their single queues are available.
	if err := closeRestoreNetworkFds(fds); err != nil {
		return &SnapshotPhaseError{Phase: "load", Outcome: SnapshotLocalValidation, cause: fmt.Errorf("release target TAP FD: %w", err)}
	}
	loadClient := fc.snapshotLoadHTTPClient()
	defer loadClient.CloseIdleConnections()
	params := ops.NewLoadSnapshotParamsWithContext(ctx).WithHTTPClient(loadClient).WithBody(&models.SnapshotLoadParams{
		MemFilePath:      memJailed,
		SnapshotPath:     &stateJailed,
		ResumeVM:         resume,
		NetworkOverrides: overrides,
	})

	fc.Logger().WithField("phase", "load").Info("Snapshot operation started")
	if _, err := snapshotAPIClient().Operations.LoadSnapshot(params); err != nil {
		failure := classifySnapshotLoadError(err)
		fc.restoreOutcomeUnknown = failure.Outcome == SnapshotOutcomeUnknown
		fc.Logger().WithFields(logrus.Fields{"phase": failure.Phase, "outcome": failure.Outcome}).Error("Snapshot operation failed")
		return failure
	}

	fc.state.set(vmReady)
	fc.Logger().WithFields(logrus.Fields{"phase": "load", "outcome": "CONFIRMED", "resume": resume}).Info("VM snapshot loaded")
	return nil
}

func (fc *firecracker) fcAddVsock(ctx context.Context, hvs types.HybridVSock) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcAddVsock", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	udsPath := hvs.UdsPath
	if fc.jailed {
		udsPath = filepath.Join("/", defaultHybridVSocketName)
	}

	// vsockID := "root"
	ctxID := defaultGuestVSockCID
	vsock := &models.Vsock{
		GuestCid: &ctxID,
		UdsPath:  &udsPath,
		VsockID:  "root",
	}

	fc.fcConfig.Vsock = vsock
}

func (fc *firecracker) fcAddNetDevice(ctx context.Context, endpoint Endpoint) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcAddNetDevice", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	ifaceID := endpoint.Name()

	// VMFds are not used by Firecracker, as it opens the tuntap
	// device by its name.  Let's just close those.
	for _, f := range endpoint.NetworkPair().VMFds {
		f.Close()
	}

	// The implementation of rate limiter is based on TBF.
	// Rate Limiter defines a token bucket with a maximum capacity (size) to store tokens, and an interval for refilling purposes (refill_time).
	// The refill-rate is derived from size and refill_time, and it is the constant rate at which the tokens replenish.
	refillTime := uint64(utils.DefaultRateLimiterRefillTimeMilliSecs)
	var rxRateLimiter models.RateLimiter
	rxSize := fc.config.RxRateLimiterMaxRate
	if rxSize > 0 {
		fc.Logger().Info("Add rx rate limiter")

		// kata-defined rxSize is in bits with scaling factors of 1000, but firecracker-defined
		// rxSize is in bytes with scaling factors of 1024, need reversion.
		rxSize = utils.RevertBytes(rxSize / 8)

		iRefillTime := int64(refillTime)
		iRxSize := int64(rxSize)
		rxTokenBucket := models.TokenBucket{
			RefillTime: &iRefillTime,
			Size:       &iRxSize,
		}
		rxRateLimiter = models.RateLimiter{
			Bandwidth: &rxTokenBucket,
		}
	}

	var txRateLimiter models.RateLimiter
	txSize := fc.config.TxRateLimiterMaxRate
	if txSize > 0 {
		fc.Logger().Info("Add tx rate limiter")

		// kata-defined txSize is in bits with scaling factors of 1000, but firecracker-defined
		// txSize is in bytes with scaling factors of 1024, need reversion.
		txSize = utils.RevertBytes(txSize / 8)
		iRefillTime := int64(refillTime)
		iTxSize := int64(txSize)
		txTokenBucket := models.TokenBucket{
			RefillTime: &iRefillTime,
			Size:       &iTxSize,
		}
		txRateLimiter = models.RateLimiter{
			Bandwidth: &txTokenBucket,
		}
	}

	ifaceCfg := &models.NetworkInterface{
		GuestMac:      endpoint.HardwareAddr(),
		IfaceID:       &ifaceID,
		HostDevName:   &endpoint.NetworkPair().TAPIface.Name,
		RxRateLimiter: &rxRateLimiter,
		TxRateLimiter: &txRateLimiter,
	}

	fc.fcConfig.NetworkInterfaces = append(fc.fcConfig.NetworkInterfaces, ifaceCfg)
}

func (fc *firecracker) fcAddBlockDrive(ctx context.Context, drive config.BlockDrive) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcAddBlockDrive", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	driveID := drive.ID
	isReadOnly := drive.ReadOnly
	isRootDevice := false

	jailedDrive, err := fc.fcJailResource(drive.File, driveID)
	if err != nil {
		fc.Logger().WithField("fcAddBlockDrive failed", err).Error()
		return err
	}
	driveFc := &models.Drive{
		DriveID:      &driveID,
		IsReadOnly:   &isReadOnly,
		IsRootDevice: &isRootDevice,
		PathOnHost:   &jailedDrive,
	}

	fc.fcConfig.Drives = append(fc.fcConfig.Drives, driveFc)

	return nil
}

// Firecracker supports replacing the host drive used once the VM has booted up
func (fc *firecracker) fcUpdateBlockDrive(ctx context.Context, path, id string) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "fcUpdateBlockDrive", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	// Use the global block index as an index into the pool of the devices
	// created for firecracker.
	driveParams := ops.NewPatchGuestDriveByIDParams()
	driveParams.SetDriveID(id)

	driveFc := &models.PartialDrive{
		DriveID:    &id,
		PathOnHost: path, //This is the only property that can be modified
	}

	driveParams.SetBody(driveFc)
	if _, err := fc.client(ctx).Operations.PatchGuestDriveByID(driveParams); err != nil {
		return err
	}

	return nil
}

// AddDevice will add extra devices to firecracker.  Limited to configure before the
// virtual machine starts.  Devices include drivers and network interfaces only.
func (fc *firecracker) AddDevice(ctx context.Context, devInfo interface{}, devType DeviceType) error {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "AddDevice", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	fc.state.RLock()
	defer fc.state.RUnlock()

	if fc.state.state == notReady {
		dev := firecrackerDevice{
			dev:     devInfo,
			devType: devType,
		}
		fc.Logger().Info("FC not ready, queueing device")
		fc.pendingDevices = append(fc.pendingDevices, dev)
		return nil
	}

	var err error
	switch v := devInfo.(type) {
	case Endpoint:
		fc.Logger().WithField("device-type-endpoint", devInfo).Info("Adding device")
		fc.fcAddNetDevice(ctx, v)
	case config.BlockDrive:
		fc.Logger().WithField("device-type-blockdrive", devInfo).Info("Adding device")
		err = fc.fcAddBlockDrive(ctx, v)
	case types.HybridVSock:
		fc.Logger().WithField("device-type-hybrid-vsock", devInfo).Info("Adding device")
		fc.fcAddVsock(ctx, v)
	default:
		fc.Logger().WithField("unknown-device-type", devInfo).Error("Adding device")
	}

	return err
}

// hotplugBlockDevice supported in Firecracker VMM
// hot add or remove a block device.
func (fc *firecracker) hotplugBlockDevice(ctx context.Context, drive config.BlockDrive, op Operation) (interface{}, error) {
	first, last, rangeErr := firecrackerBlockIndexRange(fc.config.BlockDeviceReadOnlySlots, drive.ReadOnly)
	if rangeErr != nil {
		return nil, rangeErr
	}
	if drive.Index < 0 || drive.Index >= FirecrackerDiskPoolSize || (op == AddDevice && (drive.Index < first || drive.Index >= last)) {
		return nil, fmt.Errorf("Firecracker disk index %d does not match read-only=%t slot range [%d,%d)", drive.Index, drive.ReadOnly, first, last)
	}
	if drive.Swap {
		return nil, fmt.Errorf("firecracker doesn't support swap")
	}

	var path string
	var err error
	driveID := fcDriveIndexToID(drive.Index)

	if op == AddDevice {
		//The drive placeholder has to exist prior to Update
		path, err = fc.fcJailResource(drive.File, driveID)
		if err != nil {
			fc.Logger().WithError(err).WithField("resource", drive.File).Error("Could not jail resource")
			return nil, err
		}
	} else {
		// umount the disk, it's no longer needed.
		fc.umountResource(driveID)
		// use previous raw file created at createDiskPool, that way
		// the resource is released by firecracker and it can be destroyed in the host
		if fc.jailed {
			// use path relative to the jail
			path = filepath.Join("/", driveID)
		} else {
			path = filepath.Join(fc.jailerRoot, driveID)
		}
	}

	return nil, fc.fcUpdateBlockDrive(ctx, path, driveID)
}

// hotplugAddDevice supported in Firecracker VMM
func (fc *firecracker) HotplugAddDevice(ctx context.Context, devInfo interface{}, devType DeviceType) (interface{}, error) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "HotplugAddDevice", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	switch devType {
	case BlockDev:
		return fc.hotplugBlockDevice(ctx, *devInfo.(*config.BlockDrive), AddDevice)
	default:
		fc.Logger().WithFields(logrus.Fields{"devInfo": devInfo,
			"deviceType": devType}).Warn("HotplugAddDevice: unsupported device")
		return nil, fmt.Errorf("Could not hot add device: unsupported device: %v, type: %v",
			devInfo, devType)
	}
}

// hotplugRemoveDevice supported in Firecracker VMM
func (fc *firecracker) HotplugRemoveDevice(ctx context.Context, devInfo interface{}, devType DeviceType) (interface{}, error) {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "HotplugRemoveDevice", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()

	switch devType {
	case BlockDev:
		return fc.hotplugBlockDevice(ctx, *devInfo.(*config.BlockDrive), RemoveDevice)
	default:
		fc.Logger().WithFields(logrus.Fields{"devInfo": devInfo,
			"deviceType": devType}).Error("HotplugRemoveDevice: unsupported device")
		return nil, fmt.Errorf("Could not hot remove device: unsupported device: %v, type: %v",
			devInfo, devType)
	}
}

// GetVMConsole builds the path of the console where we can read logs coming
// from the sandbox.
func (fc *firecracker) GetVMConsole(ctx context.Context, id string) (string, string, error) {
	master, slave, err := console.NewPty()
	if err != nil {
		fc.Logger().Debugf("Error create pseudo tty: %v", err)
		return consoleProtoPty, "", err
	}
	fc.console = master

	return consoleProtoPty, slave, nil
}

func (fc *firecracker) Disconnect(ctx context.Context) {
	fc.state.set(notReady)
}

// Adds all capabilities supported by firecracker implementation of hypervisor interface
func (fc *firecracker) Capabilities(ctx context.Context) types.Capabilities {
	span, _ := katatrace.Trace(ctx, fc.Logger(), "Capabilities", fcTracingTags, map[string]string{"sandbox_id": fc.id})
	defer span.End()
	var caps types.Capabilities
	caps.SetBlockDeviceHotplugSupport()

	return caps
}

func (fc *firecracker) HypervisorConfig() HypervisorConfig {
	return fc.config
}

func (fc *firecracker) ResizeVCPUs(ctx context.Context, reqVCPUs uint32) (currentVCPUs uint32, newVCPUs uint32, err error) {
	return 0, 0, nil
}

// This is used to apply cgroup information on the host.
//
// As suggested by https://github.com/firecracker-microvm/firecracker/issues/718,
// let's use `ps -T -p <pid>` to get fc vcpu info.
func (fc *firecracker) GetThreadIDs(ctx context.Context) (VcpuThreadIDs, error) {
	var vcpuInfo VcpuThreadIDs

	vcpuInfo.vcpus = make(map[int]int)
	parent, err := utils.NewProc(fc.info.PID)
	if err != nil {
		return vcpuInfo, err
	}
	children, err := parent.Children()
	if err != nil {
		return vcpuInfo, err
	}
	for _, child := range children {
		comm, err := child.Comm()
		if err != nil {
			return vcpuInfo, errors.New("Invalid fc thread info")
		}
		if !strings.HasPrefix(comm, "fc_vcpu") {
			continue
		}
		cpus := strings.SplitAfter(comm, "fc_vcpu")
		if len(cpus) != 2 {
			return vcpuInfo, errors.Errorf("Invalid fc thread info: %v", comm)
		}

		//Remove the leading whitespace
		cpuIdStr := strings.TrimSpace(cpus[1])

		cpuID, err := strconv.ParseInt(cpuIdStr, 10, 32)
		if err != nil {
			return vcpuInfo, errors.Wrapf(err, "Invalid fc thread info: %v", comm)
		}
		vcpuInfo.vcpus[int(cpuID)] = child.PID
	}

	return vcpuInfo, nil
}

func (fc *firecracker) Cleanup(ctx context.Context) error {
	fc.cleanupJail(ctx)
	return nil
}

func (fc *firecracker) GetPids() []int {
	return []int{fc.info.PID}
}

func (fc *firecracker) GetVirtioFsPid() *int {
	return nil
}

func (fc *firecracker) fromGrpc(ctx context.Context, hypervisorConfig *HypervisorConfig, j []byte) error {
	return errors.New("firecracker is not supported by VM cache")
}

func (fc *firecracker) toGrpc(ctx context.Context) ([]byte, error) {
	return nil, errors.New("firecracker is not supported by VM cache")
}

func (fc *firecracker) Save() (s hv.HypervisorState) {
	s.Pid = fc.info.PID
	s.Type = string(FirecrackerHypervisor)
	return
}

func (fc *firecracker) Load(s hv.HypervisorState) {
	fc.info.PID = s.Pid
	fc.memoryHotplug.plugged.Store(0)
	fc.memoryHotplug.reload.Store(s.Pid != 0)
}

func (fc *firecracker) Check() error {
	if err := syscall.Kill(fc.info.PID, syscall.Signal(0)); err != nil {
		return errors.Wrapf(err, "failed to ping fc process")
	}

	return nil
}

func (fc *firecracker) GenerateSocket(id string) (interface{}, error) {
	fc.Logger().Debug("Using hybrid-vsock endpoint")

	// Method is being run outside of the normal container workflow
	if fc.jailerRoot == "" {
		fc.id = id
		fc.setPaths(&fc.config)
	}

	return types.HybridVSock{
		UdsPath: fc.hybridSocketPath,
		Port:    uint32(vSockPort),
	}, nil
}

func (fc *firecracker) IsRateLimiterBuiltin() bool {
	return true
}

func (fc *firecracker) ResolveColdPlugVFIOGuestPciPaths(_ context.Context, _ []*config.VFIODev) error {
	return nil
}

// Read-only disk features are negotiated at boot and cannot change when a
// placeholder's backing file is replaced. Use the same partition for allocation,
// pool creation and attachment validation; never spill into another mode's slots.
func firecrackerBlockIndexRange(readOnlySlots uint32, readOnly bool) (int, int, error) {
	if readOnlySlots >= FirecrackerDiskPoolSize {
		return 0, 0, fmt.Errorf("block_device_read_only_slots must be between 0 and %d, got %d", FirecrackerDiskPoolSize-1, readOnlySlots)
	}
	boundary := FirecrackerDiskPoolSize - int(readOnlySlots)
	if readOnly {
		return boundary, FirecrackerDiskPoolSize, nil
	}
	return 0, boundary, nil
}
