// Copyright (c) 2018 HyperHQ Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"sync"
	"time"

	"github.com/pkg/errors"
)

const (
	defaultCheckInterval = 5 * time.Second
	watcherChannelSize   = 128
)

var monitorLog = virtLog.WithField("subsystem", "virtcontainers/monitor")

// nolint: govet
type monitor struct {
	watchers []chan error
	sandbox  *Sandbox

	wg sync.WaitGroup
	sync.Mutex

	stopCh        chan bool
	checkInterval time.Duration

	running bool

	// pauseCount > 0 while the sandbox VM is paused for a checkpoint and
	// pauseGeneration counts the pause windows seen so far. A pause window is
	// the stretch between a successful VM pause and its resume, during which
	// the agent cannot answer: an agent Check failure there says nothing about
	// the agent's health and must not become a death verdict.
	pauseCount      int
	pauseGeneration uint64

	// resumeCheckInFlight keeps at most one extra check started by resume()
	// running at a time, so repeated pause/resume cycles cannot accumulate
	// goroutines parked in a slow Check.
	resumeCheckInFlight bool

	// ctx is the context the periodic loop was started with; checks issued
	// outside that loop use it too. Guarded by the monitor lock.
	ctx context.Context
}

func newMonitor(s *Sandbox) *monitor {
	// there should only be one monitor for one sandbox,
	// so it's safe to let monitorLog as a global variable.
	monitorLog = monitorLog.WithField("sandbox", s.ID())
	return &monitor{
		sandbox:       s,
		checkInterval: defaultCheckInterval,
		stopCh:        make(chan bool, 1),
	}
}

// pause tells the monitor that the sandbox VM is paused and will not answer
// until the matching resume. Checks go on; only their verdict on the agent is
// withheld. Pause calls nest and are balanced by resume calls.
func (m *monitor) pause() {
	m.Lock()
	defer m.Unlock()

	m.pauseCount++
	m.pauseGeneration++
}

// resume tells the monitor that the sandbox VM answers again. Once no pause is
// left the monitor checks right away instead of waiting for the next tick: the
// periodic loop may be parked in a Check issued during the pause window for as
// long as that Check's timeout, and a real failure should not have to wait.
//
// That check runs in its own goroutine and is deliberately not part of the
// WaitGroup stop() waits for: stop() is called while the sandbox is being torn
// down and must not block on an agent that cannot answer. notify() checks
// m.running under the lock before reporting or marking the agent dead, so a
// late verdict from it is dropped.
func (m *monitor) resume() {
	m.Lock()
	if m.pauseCount > 0 {
		m.pauseCount--
	}
	closed := m.pauseCount == 0
	start := closed && m.running && !m.resumeCheckInFlight
	var ctx context.Context
	if start {
		m.resumeCheckInFlight = true
		ctx = m.ctx
	}
	m.Unlock()

	if start {
		go func() {
			defer func() {
				m.Lock()
				m.resumeCheckInFlight = false
				m.Unlock()
			}()
			m.watchSandbox(ctx)
		}()
	}
}

// pauseStateAtIssue records the generation even while the VM is running. A
// newer generation at failure means a pause began while the Check was in flight,
// including when that pause has already ended.
func (m *monitor) pauseStateAtIssue() (generation uint64, paused bool) {
	m.Lock()
	defer m.Unlock()

	return m.pauseGeneration, m.pauseCount > 0
}

// A failed Check is not a health verdict if it was issued inside a pause
// window or if a pause began before the failure was handled. In particular, a
// Check may span the whole window and fail after a fresh Check has succeeded.
func (m *monitor) agentFailureOverlappedPause(generation uint64, pausedAtIssue bool) bool {
	m.Lock()
	defer m.Unlock()

	return pausedAtIssue || generation != m.pauseGeneration
}

// watchSandbox checks the hypervisor and the agent once, outside the periodic
// loop, so that it is not held up by a Check that loop is parked in.
func (m *monitor) watchSandbox(ctx context.Context) {
	m.watchHypervisor(ctx)
	m.watchAgent(ctx)
}

func (m *monitor) newWatcher(ctx context.Context) (chan error, error) {
	m.Lock()
	defer m.Unlock()

	watcher := make(chan error, watcherChannelSize)
	m.watchers = append(m.watchers, watcher)

	if !m.running {
		m.running = true
		m.ctx = ctx
		m.wg.Add(1)

		// create and start agent watcher
		go func() {
			tick := time.NewTicker(m.checkInterval)
			for {
				select {
				case <-m.stopCh:
					tick.Stop()
					m.wg.Done()
					return
				case <-tick.C:
					m.watchHypervisor(ctx)
					m.watchAgent(ctx)
				}
			}
		}()
	}

	return watcher, nil
}

func (m *monitor) notify(ctx context.Context, err error) {
	m.Lock()
	defer m.Unlock()

	if !m.running {
		return
	}

	monitorLog.WithError(err).Warn("notify on errors")
	m.sandbox.agent.markDead(ctx)

	// a watcher is not supposed to close the channel
	// but just in case...
	defer func() {
		if x := recover(); x != nil {
			monitorLog.Warnf("watcher closed channel: %v", x)
		}
	}()

	for _, c := range m.watchers {
		monitorLog.WithError(err).Warn("write error to watcher")
		// throw away message can not write to channel
		// make it not stuck, the first error is useful.
		select {
		case c <- err:

		default:
			monitorLog.WithField("channel-size", watcherChannelSize).Warnf("watcher channel is full, throw notify message")
		}
	}
}

func (m *monitor) stop() {
	// wait outside of monitor lock for the watcher channel to exit.
	defer m.wg.Wait()
	monitorLog.Info("stopping monitor")

	m.Lock()
	defer m.Unlock()

	if !m.running {
		return
	}

	m.stopCh <- true
	defer func() {
		m.watchers = nil
		m.running = false
		m.pauseCount = 0
		m.pauseGeneration = 0
	}()

	// a watcher is not supposed to close the channel
	// but just in case...
	defer func() {
		if x := recover(); x != nil {
			monitorLog.Warnf("watcher closed channel: %v", x)
		}
	}()

	for _, c := range m.watchers {
		close(c)
	}
}

func (m *monitor) watchAgent(ctx context.Context) {
	generation, paused := m.pauseStateAtIssue()
	err := m.sandbox.agent.check(ctx)
	if err == nil {
		return
	}
	if m.agentFailureOverlappedPause(generation, paused) {
		// A fresh Check after resume, not this stale result, judges health.
		monitorLog.WithError(err).Debug("failed agent check overlapped a pause window, not a death verdict")
		return
	}
	// TODO: define and export error types
	m.notify(ctx, errors.Wrapf(err, "failed to ping agent"))
}

func (m *monitor) watchHypervisor(ctx context.Context) error {
	if err := m.sandbox.hypervisor.Check(); err != nil {
		m.notify(ctx, errors.Wrapf(err, "failed to ping hypervisor process"))
		return err
	}
	return nil
}
