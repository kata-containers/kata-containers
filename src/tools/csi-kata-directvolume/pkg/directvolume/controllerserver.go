//
// Copyright 2017 The Kubernetes Authors.
// Copyright (c) 2023 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

package directvolume

import (
	"context"
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/golang/protobuf/ptypes/wrappers"
	"github.com/pborman/uuid"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/container-storage-interface/spec/lib/go/csi"
	"k8s.io/klog/v2"

	"kata-containers/csi-kata-directvolume/pkg/spdkrpc"
	"kata-containers/csi-kata-directvolume/pkg/state"
	"kata-containers/csi-kata-directvolume/pkg/utils"
)

func (dv *directVolume) CreateVolume(ctx context.Context, req *csi.CreateVolumeRequest) (resp *csi.CreateVolumeResponse, finalErr error) {
	if err := dv.validateControllerServiceRequest(csi.ControllerServiceCapability_RPC_CREATE_DELETE_VOLUME); err != nil {
		klog.V(3).Infof("invalid create volume req: %v", req)
		return nil, err
	}

	if len(req.GetName()) == 0 {
		return nil, status.Error(codes.InvalidArgument, "Name missing in request")
	}
	caps := req.GetVolumeCapabilities()
	if caps == nil {
		return nil, status.Error(codes.InvalidArgument, "Volume Capabilities missing in request")
	}
	klog.Infof("createVolume with request: %+v", req)

	dv.mutex.Lock()
	defer dv.mutex.Unlock()

	capacity := int64(req.GetCapacityRange().GetRequiredBytes())
	topologies := []*csi.Topology{}
	if dv.config.EnableTopology {
		topologies = append(topologies, &csi.Topology{Segments: map[string]string{TopologyKeyNode: dv.config.NodeID}})
	}

	volumeCtx := map[string]string{
		utils.IsDirectVolume:   "False",
		utils.DirectVolumeName: req.GetName(),
	}

	kind, err := parseCreateVolumeParameters(req.GetParameters(), volumeCtx)
	if err != nil {
		return nil, err
	}

	if err := dv.validateCapacityPool(kind); err != nil {
		return nil, err
	}

	contentSrc := req.GetVolumeContentSource()

	// Need to check for already existing volume name, and if found
	// check for the requested capacity and already allocated capacity
	// If err is nil, it means the volume with the same name already exists
	// need to check if the size of existing volume is the same as in new
	// request
	if exVol, err := dv.state.GetVolumeByName(req.GetName()); err == nil {
		if exVol.VolSize < capacity {
			return nil, status.Errorf(codes.AlreadyExists, "Volume with the same name: %s but with different size already exist", req.GetName())
		}

		if contentSrc != nil {
			volumeSource := req.VolumeContentSource
			switch volumeSource.Type.(type) {
			case *csi.VolumeContentSource_Volume:
				if volumeSource.GetVolume() != nil && exVol.ParentVolID != volumeSource.GetVolume().GetVolumeId() {
					return nil, status.Error(codes.AlreadyExists, "existing volume source volume id not matching")
				}
			default:
				return nil, status.Errorf(codes.InvalidArgument, "%v not a proper volume source", volumeSource)
			}
		}

		// A retried CreateVolume may follow a failure between recording the
		// volume and allocating its backing device, so allocate again.
		if volumeCtx[utils.KataContainersDirectVolumeType] == utils.DirectVolumeTypeName {
			if err := dv.ensureDirectBackingDevice(&exVol); err != nil {
				return nil, err
			}
		}

		volumeCtx[utils.CapacityInBytes] = fmt.Sprintf("%d", exVol.VolSize)

		return &csi.CreateVolumeResponse{
			Volume: &csi.Volume{
				VolumeId:           exVol.VolID,
				CapacityBytes:      exVol.VolSize,
				VolumeContext:      volumeCtx,
				ContentSource:      contentSrc,
				AccessibleTopology: topologies,
			},
		}, nil
	}

	volumeID := uuid.NewUUID().String()

	var vol *state.Volume
	if volumeCtx[utils.KataContainersDirectVolumeType] == utils.SpdkVolumeTypeName {
		vol, err = dv.createSPDKVolume(volumeID, req.GetName(), capacity, kind)
		if err != nil {
			return nil, err
		}
	} else {
		vol, err = dv.createVolume(volumeID, req.GetName(), capacity, kind)
		if err != nil {
			klog.Errorf("failed to create volume %s: %v", volumeID, err)
			return nil, err
		}
		klog.Infof("created volume %s at path %s", vol.VolID, vol.VolPath)

		if err := dv.ensureDirectBackingDevice(vol); err != nil {
			klog.Errorf("failed to allocate backing device for volume %s: %v", volumeID, err)
			if rmErr := utils.RemoveDirectBlockDevice(volumeID, dv.config.StoragePath); rmErr != nil {
				klog.Warningf("failed to remove backing device of volume %s: %v", volumeID, rmErr)
			}
			if delErr := dv.deleteVolume(volumeID); delErr != nil {
				klog.Warningf("failed to delete volume %s: %v", volumeID, delErr)
			}
			return nil, err
		}
		klog.Infof("allocated backing device %s for volume %s", vol.Metadata["backingFile"], volumeID)
	}

	if contentSrc != nil {
		path := dv.getVolumePath(volumeID)
		volumeSource := req.VolumeContentSource
		switch volumeSource.Type.(type) {
		case *csi.VolumeContentSource_Volume:
			if srcVolume := volumeSource.GetVolume(); srcVolume != nil {
				err = dv.loadFromVolume(capacity, srcVolume.GetVolumeId(), path)
				vol.ParentVolID = srcVolume.GetVolumeId()
			}
		default:
			err = status.Errorf(codes.InvalidArgument, "%v not a proper volume source", volumeSource)
		}

		if err != nil {
			klog.V(4).Infof("VolumeSource error: %v", err)
			if delErr := dv.deleteVolume(volumeID); delErr != nil {
				klog.Infof("deleting direct volume %v failed: %v", volumeID, delErr)
			}
			return nil, err
		}
		klog.Infof("successfully populated volume %s", vol.VolID)
	}

	volumeCtx[utils.CapacityInBytes] = fmt.Sprintf("%d", capacity)

	return &csi.CreateVolumeResponse{
		Volume: &csi.Volume{
			VolumeId:           volumeID,
			CapacityBytes:      capacity,
			VolumeContext:      volumeCtx,
			ContentSource:      contentSrc,
			AccessibleTopology: topologies,
		},
	}, nil
}

// validateCapacityPool checks the pool selected by the "kind" parameter
// against the capacity tracking configuration. It must be called with
// dv.mutex held.
//
// With tracking enabled, the pool must be present and known: GetCapacity
// picks the pool from the same parameter, and an unknown or missing pool
// has no meaningful capacity. There is deliberately no fallback to
// picking "some pool with room": Go map iteration order is random, so a
// fallback would make pool accounting nondeterministic and inconsistent
// with what GetCapacity advertises, causing mis-scheduling. The
// validation is symmetric: with tracking enabled, "kind" is required;
// with tracking disabled, passing "kind" is rejected.
//
// Error codes: a request that is malformed independent of the node (kind
// missing where one is required, tracking disabled but a kind given) is
// InvalidArgument — retrying on another node cannot help. A kind that is
// well-formed but not configured *on this node* is ResourceExhausted:
// with per-node pools that is a normal outcome of the scheduler placing
// the claim on a node without that pool, and the deployed
// external-provisioner v3.6.0 only retries placement (ProvisioningReschedule
// in checkError, pkg/controller/controller.go) for ResourceExhausted —
// anything else finishes the claim on the node it was placed on.
func (dv *directVolume) validateCapacityPool(kind string) error {
	if !dv.config.Capacity.Enabled() {
		if kind != "" {
			return status.Errorf(codes.InvalidArgument, "capacity tracking is disabled, specifying %q parameter is invalid", utils.StorageKind)
		}
		return nil
	}

	if kind == "" {
		return status.Errorf(codes.InvalidArgument, "capacity tracking is enabled, storage class parameter %q must select a capacity pool", utils.StorageKind)
	}
	if _, ok := dv.config.Capacity[kind]; !ok {
		return status.Errorf(codes.ResourceExhausted,
			"capacity pool %q is not configured on node %q, configured pools: %v",
			kind, dv.config.NodeID, dv.config.Capacity.Kinds())
	}
	return nil
}

// parseCreateVolumeParameters copies the volume-context-relevant entries
// of the CreateVolume parameters into volumeCtx and returns the capacity
// pool selected via the "kind" parameter ("" when absent). Only the three
// known keys are honored; unknown keys are ignored so that the storage
// class can carry parameters consumed by other components.
func parseCreateVolumeParameters(params map[string]string, volumeCtx map[string]string) (kind string, err error) {
	for key, value := range params {
		switch strings.ToLower(key) {
		case utils.KataContainersDirectVolumeType:
			if value == utils.DirectVolumeTypeName || value == utils.SpdkVolumeTypeName {
				volumeCtx[utils.IsDirectVolume] = "True"
				volumeCtx[utils.KataContainersDirectVolumeType] = value
			}
		case utils.KataContainersDirectFsType:
			volumeCtx[utils.KataContainersDirectFsType] = value
		case utils.StorageKind:
			kind = value
			volumeCtx[utils.StorageKind] = value
		default:
			continue
		}
	}

	if volumeCtx[utils.IsDirectVolume] != "True" {
		return "", status.Errorf(codes.InvalidArgument, "parameter %s must be %q or %q",
			utils.KataContainersDirectVolumeType, utils.DirectVolumeTypeName, utils.SpdkVolumeTypeName)
	}

	return kind, nil
}

func (dv *directVolume) DeleteVolume(ctx context.Context, req *csi.DeleteVolumeRequest) (*csi.DeleteVolumeResponse, error) {
	if err := dv.validateControllerServiceRequest(csi.ControllerServiceCapability_RPC_CREATE_DELETE_VOLUME); err != nil {
		klog.V(3).Infof("invalid delete volume req: %v", req)
		return nil, err
	}

	if len(req.GetVolumeId()) == 0 {
		return nil, status.Error(codes.InvalidArgument, "Volume ID missing in request")
	}

	volId := req.GetVolumeId()
	// Non-UUID IDs cannot identify volumes created by this driver.
	if uuid.Parse(volId) == nil {
		klog.Warningf("Volume ID %s is invalid and not found: might have already deleted", volId)
		return &csi.DeleteVolumeResponse{}, nil
	}

	dv.mutex.Lock()
	defer dv.mutex.Unlock()

	vol, err := dv.state.GetVolumeByID(volId)
	if err != nil {
		// The state may have been lost while the backing device survived,
		// so release the storage path of the volume regardless.
		if err := utils.RemoveDirectBlockDevice(volId, dv.config.StoragePath); err != nil {
			return nil, status.Errorf(codes.Internal, "failed to remove backing device of volume %s: %v", volId, err)
		}
		klog.Warningf("Volume ID %s not found: might have already deleted", volId)
		return &csi.DeleteVolumeResponse{}, nil
	}

	if vol.Attached || !vol.Published.Empty() || !vol.Staged.Empty() {
		msg := fmt.Sprintf("Volume '%s' is still used (attached: %v, staged: %v, published: %v) by '%s' node",
			vol.VolID, vol.Attached, vol.Staged, vol.Published, vol.NodeID)
		klog.Warning(msg)
		return nil, status.Error(codes.FailedPrecondition, msg)
	}

	if vol.Metadata["type"] == utils.SpdkVolumeTypeName {
		bdevName := vol.Metadata["bdevName"]
		backingFile := vol.Metadata["backingFile"]

		if bdevName != "" {
			_, err := spdkrpc.Call("bdev_aio_delete", map[string]any{"name": bdevName})
			if err != nil {
				if se, ok := err.(*spdkrpc.SpdkError); ok && se.Code == spdkrpc.SpdkErrNoDevice {
					klog.Infof("SPDK bdev %s already absent (code=%d), treat as success", bdevName, se.Code)
				} else {
					klog.Errorf("Failed to delete SPDK bdev %s: %v", bdevName, err)
					return nil, status.Errorf(codes.Internal, "Failed to delete SPDK bdev: %v", err)
				}
			} else {
				klog.Infof("SPDK bdev %s deleted for volume %s", bdevName, volId)
			}
		} else {
			klog.Warningf("SPDK volume %s has no bdevName, skip SPDK deletion", volId)
		}

		if backingFile != "" {
			if err := os.Remove(backingFile); err != nil && !os.IsNotExist(err) {
				klog.Warningf("Failed to remove backing file %s for volume %s: %v", backingFile, volId, err)
			} else {
				klog.Infof("Removed backing file %s for volume %s", backingFile, volId)
			}
		}
	} else {
		// The backing device is allocated by CreateVolume and survives
		// NodeUnstageVolume, so DeleteVolume is where it is released.
		if err := utils.RemoveDirectBlockDevice(volId, dv.config.StoragePath); err != nil {
			return nil, status.Errorf(codes.Internal, "failed to remove backing device of volume %s: %v", volId, err)
		}
		klog.Infof("Removed backing device of volume %s", volId)
	}

	if err := dv.deleteVolume(volId); err != nil {
		return nil, status.Error(codes.Internal, fmt.Sprintf("failed to delete volume %v: %v", volId, err))
	}
	klog.Infof("volume %v successfully deleted", volId)

	return &csi.DeleteVolumeResponse{}, nil
}

// ensureDirectBackingDevice allocates the raw disk backing a directvol volume
// and records its path in the volume state. It is idempotent.
func (dv *directVolume) ensureDirectBackingDevice(vol *state.Volume) error {
	devicePath, err := utils.CreateDirectBlockDevice(vol.VolID, strconv.FormatInt(vol.VolSize, 10), dv.config.StoragePath)
	if err != nil {
		return status.Errorf(codes.Internal, "failed to allocate backing device for volume %s: %v", vol.VolID, err)
	}

	if vol.Metadata == nil {
		vol.Metadata = map[string]string{}
	}
	vol.Metadata["type"] = utils.DirectVolumeTypeName
	vol.Metadata["backingFile"] = *devicePath

	return dv.state.UpdateVolume(*vol)
}

func (dv *directVolume) ControllerGetCapabilities(ctx context.Context, req *csi.ControllerGetCapabilitiesRequest) (*csi.ControllerGetCapabilitiesResponse, error) {
	return &csi.ControllerGetCapabilitiesResponse{
		Capabilities: dv.getControllerServiceCapabilities(),
	}, nil
}

func (dv *directVolume) ValidateVolumeCapabilities(ctx context.Context, req *csi.ValidateVolumeCapabilitiesRequest) (*csi.ValidateVolumeCapabilitiesResponse, error) {
	if len(req.GetVolumeId()) == 0 {
		return nil, status.Error(codes.InvalidArgument, "Volume ID cannot be empty")
	}
	if len(req.VolumeCapabilities) == 0 {
		return nil, status.Error(codes.InvalidArgument, req.VolumeId)
	}

	dv.mutex.Lock()
	defer dv.mutex.Unlock()

	if _, err := dv.state.GetVolumeByID(req.GetVolumeId()); err != nil {
		klog.Warning("Validate volume vapability failed. Volume not found: might have already deleted")
		return nil, err
	}

	return &csi.ValidateVolumeCapabilitiesResponse{
		Confirmed: &csi.ValidateVolumeCapabilitiesResponse_Confirmed{
			VolumeContext:      req.GetVolumeContext(),
			VolumeCapabilities: req.GetVolumeCapabilities(),
			Parameters:         req.GetParameters(),
		},
	}, nil
}

func (dv *directVolume) GetCapacity(ctx context.Context, req *csi.GetCapacityRequest) (*csi.GetCapacityResponse, error) {
	dv.mutex.Lock()
	defer dv.mutex.Unlock()

	// Topology and volume capabilities are not part of capacity yet
	// (#14151, gap 5 is tracked separately); pools are selected only
	// via the "kind" parameter.
	if !dv.config.Capacity.Enabled() {
		// Without configured capacity tracking there is no logical
		// capacity model to report. MaxVolumeSize is a per-volume
		// size limit, not the node's available storage, so reporting
		// it as node capacity (previously the behavior, #14151 gap
		// 2a) would advertise a phantom 1TiB in the default
		// deployment. Zero is the honest answer: a scheduler seeing
		// zero merely skips this node.
		return &csi.GetCapacityResponse{
			AvailableCapacity: 0,
			MaximumVolumeSize: &wrappers.Int64Value{Value: 0},
			MinimumVolumeSize: &wrappers.Int64Value{Value: 0},
		}, nil
	}

	// Resolve the same capacity pool that CreateVolume uses (the
	// same "kind" parameter) so that both sides of the ledger agree.
	// An unknown or missing pool has no usable capacity; reporting
	// zero (rather than an error) is the honest answer for a query:
	// "at most nothing" is what the node can offer for that pool.
	kind := req.GetParameters()[storageKind]
	quantity, ok := dv.config.Capacity[kind]
	if !ok {
		return &csi.GetCapacityResponse{
			AvailableCapacity: 0,
			MaximumVolumeSize: &wrappers.Int64Value{Value: 0},
			MinimumVolumeSize: &wrappers.Int64Value{Value: 0},
		}, nil
	}

	allocated := dv.sumVolumeSizes(kind)
	// Clamp negative results to zero (#14151, gap 2b): an
	// overcommitted pool (reduced configuration, state drift, or
	// allocation paths that bypass quota enforcement) yields a
	// negative difference. A negative available_capacity violates
	// the CSI spec and is harmful downstream: stored into a
	// CSIStorageCapacity resource.Quantity, negative values can
	// overflow into a huge positive quantity that the scheduler
	// reads as abundant capacity, attracting workloads to the node
	// with the least storage. Zero is the safe answer; the warning
	// keeps the configured and allocated values visible so the drift
	// stays diagnosable.
	available := quantity.Value() - allocated
	if available < 0 {
		klog.Warningf("capacity pool %q is overcommitted: configured %d, allocated %d, reporting zero", kind, quantity.Value(), allocated)
		available = 0
	}

	// Enforce 0 <= maximum_volume_size <= available_capacity, also
	// respecting the configured per-volume maximum (MaxVolumeSize).
	maxVolumeSize := dv.config.MaxVolumeSize
	if maxVolumeSize > available {
		maxVolumeSize = available
	}

	return &csi.GetCapacityResponse{
		AvailableCapacity: available,
		MaximumVolumeSize: &wrappers.Int64Value{Value: maxVolumeSize},
		MinimumVolumeSize: &wrappers.Int64Value{Value: 0},
	}, nil
}

func (dv *directVolume) validateControllerServiceRequest(c csi.ControllerServiceCapability_RPC_Type) error {
	if c == csi.ControllerServiceCapability_RPC_UNKNOWN {
		return nil
	}

	for _, cap := range dv.getControllerServiceCapabilities() {
		if c == cap.GetRpc().GetType() {
			return nil
		}
	}
	return status.Errorf(codes.InvalidArgument, "unsupported capability %s", c)
}

func (dv *directVolume) getControllerServiceCapabilities() []*csi.ControllerServiceCapability {
	cl := []csi.ControllerServiceCapability_RPC_Type{
		csi.ControllerServiceCapability_RPC_CREATE_DELETE_VOLUME,
	}

	var csc []*csi.ControllerServiceCapability

	for _, cap := range cl {
		csc = append(csc, &csi.ControllerServiceCapability{
			Type: &csi.ControllerServiceCapability_Rpc{
				Rpc: &csi.ControllerServiceCapability_RPC{
					Type: cap,
				},
			},
		})
	}

	return csc
}

func (dv *directVolume) ControllerModifyVolume(context.Context, *csi.ControllerModifyVolumeRequest) (*csi.ControllerModifyVolumeResponse, error) {
	return nil, status.Error(codes.Unimplemented, "controllerModifyVolume is not supported")
}

func (dv *directVolume) ListVolumes(ctx context.Context, req *csi.ListVolumesRequest) (*csi.ListVolumesResponse, error) {
	return &csi.ListVolumesResponse{}, nil
}

func (dv *directVolume) ControllerGetVolume(ctx context.Context, req *csi.ControllerGetVolumeRequest) (*csi.ControllerGetVolumeResponse, error) {
	return &csi.ControllerGetVolumeResponse{}, nil
}

func (dv *directVolume) ControllerPublishVolume(ctx context.Context, req *csi.ControllerPublishVolumeRequest) (*csi.ControllerPublishVolumeResponse, error) {

	return &csi.ControllerPublishVolumeResponse{}, nil
}

func (dv *directVolume) ControllerUnpublishVolume(ctx context.Context, req *csi.ControllerUnpublishVolumeRequest) (*csi.ControllerUnpublishVolumeResponse, error) {

	return &csi.ControllerUnpublishVolumeResponse{}, nil
}

func (dv *directVolume) CreateSnapshot(ctx context.Context, req *csi.CreateSnapshotRequest) (*csi.CreateSnapshotResponse, error) {

	return &csi.CreateSnapshotResponse{}, nil
}

func (dv *directVolume) DeleteSnapshot(ctx context.Context, req *csi.DeleteSnapshotRequest) (*csi.DeleteSnapshotResponse, error) {

	return &csi.DeleteSnapshotResponse{}, nil
}

func (dv *directVolume) ListSnapshots(ctx context.Context, req *csi.ListSnapshotsRequest) (*csi.ListSnapshotsResponse, error) {

	return &csi.ListSnapshotsResponse{}, nil
}

func (dv *directVolume) ControllerExpandVolume(ctx context.Context, req *csi.ControllerExpandVolumeRequest) (*csi.ControllerExpandVolumeResponse, error) {

	return &csi.ControllerExpandVolumeResponse{}, nil
}
