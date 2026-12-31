// Copyright (c) 2014,2015,2016 Docker, Inc.
// Copyright (c) 2017 Intel Corporation
// Copyright (c) 2018 HyperHQ Inc.
// Copyright (c) 2021 Adobe Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"context"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"os/user"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	containerd_types "github.com/containerd/containerd/api/types"
	"github.com/containerd/containerd/v2/core/mount"
	"github.com/containerd/typeurl/v2"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/utils"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/annotations"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/rootless"
	"github.com/opencontainers/runtime-spec/specs-go"
	"github.com/pkg/errors"
	"github.com/sirupsen/logrus"

	_ "github.com/containerd/containerd/api/types/runc/options"
	crioption "github.com/containerd/containerd/api/types/runtimeoptions/v1"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils/katatrace"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	"tags.cncf.io/container-device-interface/pkg/cdi"
)

type startManagementServerFunc func(s *service, ctx context.Context, ociSpec *specs.Spec)

var defaultStartManagementServerFunc startManagementServerFunc = func(s *service, ctx context.Context, ociSpec *specs.Spec) {
	go s.startManagementServer(ctx, ociSpec)
	shimLog.Info("management server started")
}

var configureNonRootHypervisorFunc = configureNonRootHypervisor

func copyLayersToMounts(rootFs *virtcontainers.RootFs, spec *specs.Spec) error {
	for _, o := range rootFs.Options {
		if !strings.HasPrefix(o, annotations.FileSystemLayer) {
			continue
		}

		fields := strings.Split(o[len(annotations.FileSystemLayer):], ",")
		if len(fields) < 2 {
			return fmt.Errorf("Missing fields in rootfs layer: %q", o)
		}

		spec.Mounts = append(spec.Mounts, specs.Mount{
			Destination: "/run/kata-containers/sandbox/layers/" + filepath.Base(fields[0]),
			Type:        fields[1],
			Source:      fields[0],
			Options:     fields[2:],
		})
	}

	return nil
}

type restoreMetadata struct {
	checkpointPath   string
	guestContainerID string
	blockDrives      []virtcontainers.RootfsDiff
	source           *virtcontainers.RestoreSource
}

func parseRestoreMetadata(r *taskAPI.CreateTaskRequest) (*restoreMetadata, error) {
	if r == nil {
		return nil, nil
	}

	restorePath := strings.TrimSpace(r.Checkpoint)
	if restorePath == "" {
		return nil, nil
	}

	configPath := filepath.Join(restorePath, checkpointConfigDumpFile)
	configFile, err := os.Open(configPath)
	if err != nil {
		return nil, fmt.Errorf("open restore checkpoint metadata %s: %w", configPath, err)
	}
	defer configFile.Close()

	var checkpointConfig checkpointConfigDump
	if err := json.NewDecoder(configFile).Decode(&checkpointConfig); err != nil {
		return nil, fmt.Errorf("decode restore checkpoint metadata %s: %w", configPath, err)
	}
	if checkpointConfig.ID == "" {
		return nil, fmt.Errorf("restore checkpoint metadata %s has no container ID", configPath)
	}
	if checkpointConfig.Source != nil {
		if err := checkpointConfig.Source.Validate(); err != nil {
			return nil, err
		}
		if checkpointConfig.ID != checkpointConfig.Source.Workload.GuestID {
			return nil, fmt.Errorf("checkpoint metadata conflicts with source identity")
		}
	}

	// Writable-rootfs checkpoints record the workload drives they exported.
	// Their images must be staged into the restore target's drive pool.
	var rootfsDiffs []virtcontainers.RootfsDiff
	for _, bd := range checkpointConfig.BlockDrives {
		if bd.BlockDriveID == "" || bd.File == "" {
			return nil, fmt.Errorf("restore checkpoint metadata %s has incomplete block drive entry %+v", configPath, bd)
		}
		rootfsDiffs = append(rootfsDiffs, virtcontainers.RootfsDiff{
			BlockDriveID: bd.BlockDriveID,
			Slot:         bd.Slot,
			ImagePath:    filepath.Join(restorePath, bd.File),
		})
	}

	return &restoreMetadata{
		checkpointPath:   restorePath,
		guestContainerID: checkpointConfig.ID,
		blockDrives:      rootfsDiffs,
		source:           checkpointConfig.Source,
	}, nil
}

func validateRestoreRequest(containerType virtcontainers.ContainerType, checkpoint string, restoreMarked bool) error {
	hasCheckpoint := strings.TrimSpace(checkpoint) != ""
	if !hasCheckpoint && !restoreMarked {
		return nil
	}
	if !hasCheckpoint {
		return fmt.Errorf("%s=true requires a checkpoint path", restoreIntentAnnotation)
	}

	switch containerType {
	case virtcontainers.PodSandbox:
		if restoreMarked {
			return fmt.Errorf("PodSandbox phase-one VM restore must not set %s=true", restoreIntentAnnotation)
		}
	case virtcontainers.PodContainer:
		if !restoreMarked {
			return fmt.Errorf("PodContainer phase-two restore requires %s=true", restoreIntentAnnotation)
		}
	case virtcontainers.SingleContainer:
		if !restoreMarked {
			return fmt.Errorf("legacy single-container VM restore requires %s=true", restoreIntentAnnotation)
		}
	default:
		return fmt.Errorf("VM restore is unsupported for container type %q", containerType)
	}
	return nil
}

func create(ctx context.Context, s *service, r *taskAPI.CreateTaskRequest) (*container, error) {
	rootFs := virtcontainers.RootFs{}
	if len(r.Rootfs) == 1 {
		m := r.Rootfs[0]
		rootFs.Source = m.Source
		rootFs.Type = m.Type
		rootFs.Options = m.Options
	}

	detach := !r.Terminal
	ociSpec, bundlePath, err := loadSpec(r)
	if err != nil {
		return nil, err
	}

	if err := copyLayersToMounts(&rootFs, ociSpec); err != nil {
		return nil, err
	}

	containerType, err := oci.ContainerType(*ociSpec)
	if err != nil {
		return nil, err
	}
	restoreMarked := isVMRestoreSpec(*ociSpec)
	if err := validateRestoreRequest(containerType, r.Checkpoint, restoreMarked); err != nil {
		return nil, err
	}

	disableOutput := noNeedForOutput(detach, ociSpec.Process.Terminal)
	rootfs := filepath.Join(r.Bundle, "rootfs")

	runtimeConfig, err := loadRuntimeConfig(s, r)
	if err != nil {
		return nil, err
	}

	restore, err := parseRestoreMetadata(r)
	if err != nil {
		shimLog.WithError(err).WithField("container", r.ID).Error("restore checkpoint metadata rejected")
		return nil, err
	}
	// A workload restore reaching its own shim with CRI pod-container
	// annotations is the legacy direct-CRI protocol (historically ea60b32f6c):
	// the checkpoint VM itself carries the workload, so create a standalone
	// single-container VM restore instead of adopting into a sandbox that was
	// never restored. Checkpoint() embeds RestoreSource identity in every
	// PodContainer checkpoint (the same export serves both protocols), so the
	// dispatch must DISCARD it: standalone restore adopts nothing to validate,
	// and the host task binds via config.dump id. Inside a sandbox shim
	// (phase two) the request keeps its adoption dispatch and its source.
	if containerType == virtcontainers.PodContainer && restore != nil && s.sandbox == nil {
		if restore.source != nil {
			shimLog.WithFields(logrus.Fields{
				"container": r.ID,
				"phase":     "create",
			}).Info("discarding two-phase source identity from standalone VM restore dispatch")
			restore.source = nil
		}
		shimLog.WithFields(logrus.Fields{
			"container": r.ID,
			"phase":     "create",
		}).Info("legacy direct-CRI workload restore dispatched as standalone VM restore")
		containerType = virtcontainers.SingleContainer
	}
	if restore != nil {
		if containerType != virtcontainers.SingleContainer && restore.source == nil {
			return nil, fmt.Errorf("missing source identity for CRI VM restore")
		}
		shimLog.WithFields(logrus.Fields{
			"container":      r.ID,
			"containerType":  containerType,
			"guestContainer": restore.guestContainerID,
			"phase":          "create",
		}).Info("restore checkpoint metadata accepted")
	}
	switch containerType {
	case virtcontainers.PodSandbox, virtcontainers.SingleContainer:
		if s.sandbox != nil {
			return nil, fmt.Errorf("cannot create another sandbox in sandbox: %s", s.sandbox.ID())
		}

		s.config = runtimeConfig
		err = coldPlugDevices(ctx, s, ociSpec)
		if err != nil {
			return nil, fmt.Errorf("device cold plug failed: %w", err)
		}

		// create tracer
		// This is the earliest location we can create the tracer because we must wait
		// until the runtime config is loaded
		jaegerConfig := &katatrace.JaegerConfig{
			JaegerEndpoint: s.config.JaegerEndpoint,
			JaegerUser:     s.config.JaegerUser,
			JaegerPassword: s.config.JaegerPassword,
		}
		_, err = katatrace.CreateTracer("kata", jaegerConfig)
		if err != nil {
			if restore != nil {
				return nil, fmt.Errorf("restore tracer setup failed: %w", err)
			}
			return nil, err
		}

		// create root span
		// rootSpan will be ended when the entire trace is ended
		rootSpan, newCtx := katatrace.Trace(s.ctx, shimLog, "rootSpan", shimTracingTags)
		s.rootCtx = newCtx
		s.rootSpan = rootSpan

		// create span
		span, newCtx := katatrace.Trace(s.rootCtx, shimLog, "create", shimTracingTags)
		s.ctx = newCtx
		defer span.End()

		// Sandbox sizing information *may* be provided in two scenarios:
		//   1. The upper layer runtime (ie, containerd or crio) provide sandbox sizing information as an annotation
		//	in the 'sandbox container's' spec. This would typically be a scenario where as part of a create sandbox
		//	request the upper layer runtime receives this information as part of a pod, and makes it available to us
		//	for sizing purposes.
		//   2. If this is not a sandbox infrastructure container, but instead a standalone single container (analogous to "docker run..."),
		//	then the container spec itself will contain appropriate sizing information for the entire sandbox (since it is
		//	a single container.
		if containerType == virtcontainers.PodSandbox {
			s.config.SandboxCPUs, s.config.SandboxMemMB = oci.CalculateSandboxSizing(ociSpec)
		} else {
			s.config.SandboxCPUs, s.config.SandboxMemMB = oci.CalculateContainerSizing(ociSpec)
		}

		if rootFs.Mounted, err = checkAndMount(s, r); err != nil {
			if restore != nil {
				return nil, fmt.Errorf("restore rootfs setup failed: %w", err)
			}
			return nil, err
		}

		defer func() {
			if err != nil && rootFs.Mounted {
				if err2 := mount.UnmountAll(rootfs, 0); err2 != nil {
					shimLog.WithField("container-type", containerType).WithError(err2).Warn("failed to cleanup rootfs mount")
				}
			}
		}()

		katautils.HandleFactory(ctx, vci, s.config)
		rootless.SetRootless(s.config.HypervisorConfig.Rootless)
		var rollbackRootlessSetup func()
		if rootless.IsRootless() {
			rollbackRootlessSetup, err = configureNonRootHypervisorFunc(s.config, r.ID)
			if err != nil {
				return nil, err
			}
			defer func() {
				if rollbackRootlessSetup != nil {
					rollbackRootlessSetup()
				}
			}()
		}

		// config.WithCDI() has used the CDI annotations to inject
		// host-side devices. As these annotations reference device kinds
		// that don't exist in the guest (e.g., nvidia.com/pgpu), we
		// remove them before creating the sandbox and the containers
		// within it.
		removeCDIAnnotations(ociSpec.Annotations)

		// Pass service's context instead of local ctx to CreateSandbox(), since local
		// ctx will be canceled after this rpc service call, but the sandbox will live
		// across multiple rpc service calls.
		//
		var restoreConfig *virtcontainers.VMRestoreConfig
		if restore != nil {
			restoreConfig = &virtcontainers.VMRestoreConfig{
				SourcePath:             restore.checkpointPath,
				PendingWorkloadGuestID: restore.guestContainerID,
				Source:                 restore.source,
				DeferWorkloadAdoption:  containerType == virtcontainers.PodSandbox,
				RootfsDiffs:            restore.blockDrives,
			}
		}
		sandbox, _, err := katautils.CreateSandbox(s.ctx, vci, *ociSpec, *s.config, rootFs, r.ID, bundlePath, disableOutput, false, restoreConfig)
		if err != nil {
			if restore != nil {
				return nil, fmt.Errorf("restore sandbox creation failed: %w", err)
			}
			return nil, err
		}
		s.sandbox = sandbox
		rollbackRootlessSetup = nil
		pid, err := s.sandbox.GetHypervisorPid()
		if err != nil {
			if restore != nil {
				return nil, fmt.Errorf("restore hypervisor pid lookup failed: %w", err)
			}
			return nil, err
		}
		s.hpid = uint32(pid)

		if defaultStartManagementServerFunc != nil {
			defaultStartManagementServerFunc(s, ctx, ociSpec)
		}

	case virtcontainers.PodContainer:
		span, ctx := katatrace.Trace(s.ctx, shimLog, "create", shimTracingTags)
		defer span.End()

		if s.sandbox == nil {
			return nil, fmt.Errorf("BUG: Cannot start the container, since the sandbox hasn't been created")
		}
		if restore != nil {
			validator, ok := s.sandbox.(interface {
				ValidateRestoreSource(*virtcontainers.RestoreSource) error
			})
			if !ok {
				return nil, fmt.Errorf("sandbox cannot validate source identity")
			}
			if err := validator.ValidateRestoreSource(restore.source); err != nil {
				return nil, err
			}
		}

		if restore == nil {
			if rootFs.Mounted, err = checkAndMount(s, r); err != nil {
				return nil, err
			}

			defer func() {
				if err != nil && rootFs.Mounted {
					if err2 := mount.UnmountAll(rootfs, 0); err2 != nil {
						shimLog.WithField("container-type", containerType).WithError(err2).Warn("failed to cleanup rootfs mount")
					}
				}
			}()
		}

		// CDI annotations have been processed during PodSandbox creation
		// and cold-plug. CDI annotations referencing device kinds that
		// exist in the guest (e.g., nvidia.com/gpu) will be generated
		// during device attachment.
		removeCDIAnnotations(ociSpec.Annotations)

		if restore != nil {
			_, err = katautils.AdoptRestoredContainer(ctx, s.sandbox, *ociSpec, r.ID, bundlePath, disableOutput, restore.guestContainerID)
		} else {
			_, err = katautils.CreateContainer(ctx, s.sandbox, *ociSpec, rootFs, r.ID, bundlePath, disableOutput, runtimeConfig.DisableGuestEmptyDir)
		}
		if err != nil {
			return nil, err
		}
	}

	container, err := newContainer(s, r, containerType, ociSpec, rootFs.Mounted)
	if err != nil {
		return nil, err
	}
	container.restored = restore != nil
	if restore != nil {
		if restore.source != nil {
			identity := restore.source.Workload
			if containerType == virtcontainers.PodSandbox {
				identity = restore.source.Infra
			}
			container.guestProcessID = identity.GuestID
			container.guestInitExecToken = identity.InitExecToken
		} else if containerType == virtcontainers.SingleContainer {
			container.guestProcessID = restore.guestContainerID
		}
	}

	return container, nil
}

func loadSpec(r *taskAPI.CreateTaskRequest) (*specs.Spec, string, error) {
	// Checks the MUST and MUST NOT from OCI runtime specification
	bundlePath, err := validBundle(r.ID, r.Bundle)
	if err != nil {
		return nil, "", err
	}

	ociSpec, err := compatoci.ParseConfigJSON(bundlePath)
	if err != nil {
		return nil, "", err
	}

	return &ociSpec, bundlePath, nil
}

// Config override ordering(high to low):
// 1. shimv2 create task option
// 2. environment
func loadRuntimeConfig(s *service, r *taskAPI.CreateTaskRequest) (*oci.RuntimeConfig, error) {
	if s.config != nil {
		return s.config, nil
	}
	configPath := ""
	if r.Options != nil {
		v, err := typeurl.UnmarshalAny(r.Options)
		if err != nil {
			return nil, err
		}
		option, ok := v.(*crioption.Options)
		// cri default runtime handler will pass a linux runc options,
		// and we'll ignore it.
		if ok {
			configPath = option.ConfigPath
		}
	}

	// Try to get the config file from the env KATA_CONF_FILE
	if configPath == "" {
		envConfigPath := os.Getenv("KATA_CONF_FILE")
		if envConfigPath != "" {
			if isShippedKataConfigPath(envConfigPath) {
				configPath = envConfigPath
			} else {
				return nil, fmt.Errorf("invalid KATA_CONF_FILE %q: only shipped Kata configuration files are accepted", envConfigPath)
			}
		}
	}

	_, runtimeConfig, err := katautils.LoadConfiguration(configPath, false)
	if err != nil {
		return nil, err
	}

	// For the unit test, the config will be predefined
	if s.config == nil {
		s.config = &runtimeConfig
	}

	return &runtimeConfig, nil
}

func isShippedKataConfigPath(configPath string) bool {
	resolvedConfigPath, err := katautils.ResolvePath(configPath)
	if err != nil {
		return false
	}

	for _, defaultConfigPath := range katautils.GetDefaultConfigFilePaths() {
		resolvedDefaultPath, err := katautils.ResolvePath(defaultConfigPath)
		if err != nil {
			continue
		}

		if resolvedConfigPath == resolvedDefaultPath {
			return true
		}
	}

	return false
}

func checkAndMount(s *service, r *taskAPI.CreateTaskRequest) (bool, error) {
	if len(r.Rootfs) == 1 {
		m := r.Rootfs[0]

		// Plug the block backed rootfs directly instead of mounting it.
		if katautils.IsBlockDevice(m.Source) && !s.config.HypervisorConfig.DisableBlockDeviceUse {
			return false, nil
		}

		if virtcontainers.HasOptionPrefix(m.Options, annotations.FileSystemLayer) {
			return false, nil
		}

		if virtcontainers.IsErofsRootFS(virtcontainers.RootFs{Options: m.Options, Type: m.Type}) {
			return false, nil
		}

		if virtcontainers.IsNydusRootFSType(m.Type) {
			// if kata + nydus, do not mount
			return false, nil
		}
	}
	rootfs := filepath.Join(r.Bundle, "rootfs")
	if err := doMount(r.Rootfs, rootfs); err != nil {
		return false, err
	}
	return true, nil
}

func doMount(mounts []*containerd_types.Mount, rootfs string) error {
	if len(mounts) == 0 {
		return nil
	}

	if _, err := os.Stat(rootfs); os.IsNotExist(err) {
		if err := os.Mkdir(rootfs, 0711); err != nil {
			return err
		}
	}

	for _, rm := range mounts {
		m := &mount.Mount{
			Type:    rm.Type,
			Source:  rm.Source,
			Options: rm.Options,
		}
		if err := m.Mount(rootfs); err != nil {
			return errors.Wrapf(err, "failed to mount rootfs component %v", m)
		}
	}
	return nil
}

func configureNonRootHypervisor(runtimeConfig *oci.RuntimeConfig, sandboxID string) (rollback func(), err error) {
	userName, err := utils.CreateVmmUser(sandboxID)
	if err != nil {
		return nil, err
	}
	var runtimeUID *uint32
	rollback = func() {
		if runtimeUID != nil {
			if err := rootless.RemoveVmmUserRuntimeDir(*runtimeUID); err != nil {
				shimLog.WithFields(logrus.Fields{
					"path":       rootless.VmmUserRuntimeDir(*runtimeUID),
					"sandbox_id": sandboxID,
				}).WithError(err).Warn("failed to remove rootless runtime directory")
			}
		}

		if err := utils.RemoveVmmUser(userName); err != nil {
			shimLog.WithFields(logrus.Fields{
				"user_name":  userName,
				"sandbox_id": sandboxID,
			}).WithError(err).Warn("failed to remove rootless VMM user")
		}
	}
	defer func() {
		if err != nil {
			rollback()
		}
	}()

	u, err := user.Lookup(userName)
	if err != nil {
		return nil, err
	}

	parsedUID, err := strconv.ParseInt(u.Uid, 10, 64)
	if err != nil {
		return nil, err
	}
	if parsedUID < 0 || parsedUID > math.MaxUint32 {
		return nil, fmt.Errorf("rootless UID %q is outside the uint32 range", u.Uid)
	}
	if parsedUID > math.MaxInt {
		return nil, fmt.Errorf("rootless UID %q exceeds the platform int range", u.Uid)
	}
	parsedGID, err := strconv.ParseInt(u.Gid, 10, 64)
	if err != nil {
		return nil, err
	}
	if parsedGID < 0 || parsedGID > math.MaxUint32 {
		return nil, fmt.Errorf("rootless GID %q is outside the uint32 range", u.Gid)
	}
	if parsedGID > math.MaxInt {
		return nil, fmt.Errorf("rootless GID %q exceeds the platform int range", u.Gid)
	}
	runtimeUIDValue := uint32(parsedUID)
	runtimeGIDValue := uint32(parsedGID)
	chownUID := int(parsedUID)
	chownGID := int(parsedGID)
	runtimeConfig.HypervisorConfig.Uid = runtimeUIDValue
	runtimeConfig.HypervisorConfig.User = userName
	runtimeConfig.HypervisorConfig.Gid = runtimeGIDValue
	runtimeUID = &runtimeUIDValue
	shimLog.WithFields(logrus.Fields{
		"user_name":  userName,
		"uid":        runtimeUIDValue,
		"gid":        runtimeGIDValue,
		"sandbox_id": sandboxID,
	}).Debug("successfully created a non root user for the hypervisor")

	userTmpDir := rootless.VmmUserRuntimeDir(runtimeConfig.HypervisorConfig.Uid)
	_, err = os.Stat(userTmpDir)
	// Clean up the directory created by the previous run
	if !os.IsNotExist(err) {
		if err = os.RemoveAll(userTmpDir); err != nil {
			return nil, err
		}
	}

	if err = os.Mkdir(userTmpDir, virtcontainers.DirMode); err != nil {
		return nil, err
	}
	if err = syscall.Chown(userTmpDir, chownUID, chownGID); err != nil {
		return nil, err
	}

	if err = os.Setenv("XDG_RUNTIME_DIR", userTmpDir); err != nil {
		return nil, err
	}

	info, err := os.Stat("/dev/kvm")
	if err != nil {
		return nil, err
	}
	if stat, ok := info.Sys().(*syscall.Stat_t); ok {
		// Add the kvm group to the hypervisor supplemental group so that the hypervisor process can access /dev/kvm
		runtimeConfig.HypervisorConfig.Groups = append(runtimeConfig.HypervisorConfig.Groups, stat.Gid)
		return rollback, nil
	}
	return nil, fmt.Errorf("failed to get the gid of /dev/kvm")
}

func removeCDIAnnotations(annotations map[string]string) {
	if annotations == nil {
		return
	}

	for key := range annotations {
		if strings.HasPrefix(key, cdi.AnnotationPrefix) {
			shimLog.Debugf("removing CDI annotation: %s=%s", key, annotations[key])
			delete(annotations, key)
		}
	}
}
