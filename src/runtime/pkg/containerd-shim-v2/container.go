// Copyright (c) 2018 HyperHQ Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"io"
	"sync"
	"time"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	"github.com/containerd/containerd/api/types/task"
	"github.com/containerd/errdefs"
	"github.com/containerd/errdefs/pkg/errgrpc"
	"github.com/opencontainers/runtime-spec/specs-go"

	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
)

type container struct {
	s                  *service
	ttyio              *ttyIO
	spec               *specs.Spec
	exitTime           time.Time
	execsMu            sync.RWMutex
	execs              map[string]*exec
	exitIOch           chan struct{}
	stdinPipe          io.WriteCloser
	stdinCloser        chan struct{}
	exitCh             chan uint32
	id                 string
	stdin              string
	stdout             string
	stderr             string
	bundle             string
	cType              vc.ContainerType
	exit               uint32
	status             task.Status
	terminal           bool
	mounted            bool
	restored           bool
	guestProcessID     string
	guestInitExecToken string

	// teardownMu is held by wait() from publishing the exit of the init
	// process until StopContainer has finished, and taken by Delete, so
	// Delete never acts on a container that is still being stopped.
	teardownMu sync.Mutex
}

func (c *container) initProcessID() string {
	if c.guestInitExecToken != "" {
		return c.guestInitExecToken
	}
	if c.guestProcessID != "" {
		return c.guestProcessID
	}
	return c.id
}

func newContainer(s *service, r *taskAPI.CreateTaskRequest, containerType vc.ContainerType, spec *specs.Spec, mounted bool) (*container, error) {
	if r == nil {
		return nil, errgrpc.ToGRPCf(errdefs.ErrInvalidArgument, " CreateTaskRequest points to nil")
	}

	// in order to avoid deferencing a nil pointer in test
	if spec == nil {
		spec = &specs.Spec{}
	}

	c := &container{
		s:           s,
		spec:        spec,
		id:          r.ID,
		bundle:      r.Bundle,
		stdin:       r.Stdin,
		stdout:      r.Stdout,
		stderr:      r.Stderr,
		terminal:    r.Terminal,
		cType:       containerType,
		execs:       make(map[string]*exec),
		status:      task.Status_CREATED,
		exitIOch:    make(chan struct{}),
		exitCh:      make(chan uint32, 1),
		stdinCloser: make(chan struct{}),
		mounted:     mounted,
	}
	return c, nil
}
