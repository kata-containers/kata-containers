// Copyright (c) 2026 BoCloud Inc.
//
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"errors"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/assert"
)

// A Check that the monitor issues while the sandbox VM is paused for a
// checkpoint can never be answered: it waits out its whole timeout on a
// transport the guest cannot service. That timeout says nothing about agent
// health, yet the monitor treats it as a verdict, marks the agent dead and
// tears the sandbox down (the workload then exits 255). These tests pin the
// fix: while the sandbox is inside its checkpoint pause window the monitor
// must not turn an agent Check failure into a death verdict, and it must go
// back to normal checking as soon as the VM is resumed.
//
// The tests go through the production paths. Sandbox.Monitor() starts the
// monitor that Sandbox.PauseVM and Sandbox.ResumeVM use, and every window is
// opened and closed through those two methods, as the checkpoint path does.

var errAgentCheckTimedOut = errors.New("CheckRequest timed out")

// checkpointScriptAgent is an agent whose Check answers follow a script
// toggled by the test: while "paused" every Check reports the timeout a
// paused guest produces; once "resumed" it answers with the timeout when dead
// is set, and with success otherwise.
type checkpointScriptAgent struct {
	mockAgent

	paused atomic.Bool

	// dead makes every Check outside the pause window fail, whatever the
	// reason the test has in mind for it.
	dead atomic.Bool

	checksDuringPause atomic.Int64
	checksAfterResume atomic.Int64
	deadCalls         atomic.Bool
}

func (a *checkpointScriptAgent) check(ctx context.Context) error {
	if a.paused.Load() {
		a.checksDuringPause.Add(1)
		return errAgentCheckTimedOut
	}
	a.checksAfterResume.Add(1)
	if a.dead.Load() {
		return errAgentCheckTimedOut
	}
	return nil
}

func (a *checkpointScriptAgent) markDead(ctx context.Context) {
	a.deadCalls.Store(true)
}

// blockingPauseAgent is a checkpointScriptAgent that can be told to hold a
// Check until the test releases it, and then answer it with the pause timeout.
// "started" counts the Checks it is holding and "finished" the ones it has
// answered, so a test can tell when the monitor is parked inside a Check.
type blockingPauseAgent struct {
	checkpointScriptAgent

	// holdNext makes it hold the first Check that arrives after holdNext is
	// set, whether or not the VM is paused at that moment.
	holdNext atomic.Bool
	started  atomic.Int64
	finished atomic.Int64
	release  chan struct{}
	// releaseOnce lets a Cleanup release the held Check exactly once, however
	// the test ended. (Nothing else closes release in the tests that hold a
	// Check across a failing assertion.)
	releaseOnce sync.Once
}

func newBlockingPauseAgent() *blockingPauseAgent {
	return &blockingPauseAgent{release: make(chan struct{})}
}

func (a *blockingPauseAgent) check(ctx context.Context) error {
	if a.holdNext.CompareAndSwap(true, false) {
		a.started.Add(1)
		<-a.release
		a.finished.Add(1)
		return errAgentCheckTimedOut
	}
	return a.checkpointScriptAgent.check(ctx)
}

// pauseResumeHypervisor answers the pause and resume calls of the mock
// hypervisor with whatever the test prescribed.
type pauseResumeHypervisor struct {
	mockHypervisor

	pauseErr  error
	resumeErr error
}

func (h *pauseResumeHypervisor) PauseVM(ctx context.Context) error  { return h.pauseErr }
func (h *pauseResumeHypervisor) ResumeVM(ctx context.Context) error { return h.resumeErr }

// deadHypervisor stands in for a hypervisor whose process is gone.
type deadHypervisor struct {
	mockHypervisor

	// die swaps the verdict of Check: nil while false, the dead error once set.
	die atomic.Bool
}

func (h *deadHypervisor) Check() error {
	if h.die.Load() {
		return errors.New("failed to ping fc process: no such process")
	}
	return nil
}

// These tests exercise the production Monitor, PauseVM and ResumeVM methods,
// not sandbox provisioning. Initialize only the running state they require:
// createSandbox would otherwise depend on host devices, cgroups and mounts.
func newPauseAwareMonitorSandbox(t *testing.T, a agent, interval time.Duration, h Hypervisor) (*Sandbox, chan error) {
	t.Helper()
	if h == nil {
		h = &mockHypervisor{}
	}
	s := &Sandbox{
		id:         t.Name(),
		hypervisor: h,
		agent:      a,
		state:      types.SandboxState{State: types.StateRunning},
	}

	// Set the test interval before Monitor starts its periodic loop.
	m := newMonitor(s)
	m.checkInterval = interval
	s.monitor = m
	ch, err := s.Monitor(context.Background())
	if err != nil {
		t.Fatalf("Sandbox.Monitor: %v", err)
	}
	t.Cleanup(m.stop)
	return s, ch
}

// drainNotifications reads every notification already queued on the watcher
// channel and returns them.
func drainNotifications(ch chan error) []error {
	var out []error
	for {
		select {
		case err := <-ch:
			out = append(out, err)
		default:
			return out
		}
	}
}

// waitForChecks blocks until count reaches n or the deadline passes.
func waitForChecks(count *atomic.Int64, n int64, timeout time.Duration) bool {
	deadline := time.Now().Add(timeout)
	for count.Load() < n {
		if time.Now().After(deadline) {
			return false
		}
		time.Sleep(2 * time.Millisecond)
	}
	return true
}

// expectHypervisorDeathReport waits for one notification and requires it to be
// the hypervisor's, not the agent's.
func expectHypervisorDeathReport(t *testing.T, ch chan error, why string) {
	t.Helper()
	select {
	case err := <-ch:
		assert.NotNil(t, err)
		if err != nil {
			assert.Contains(t, err.Error(), "failed to ping hypervisor process",
				"the report must be the hypervisor's death, not the agent timeout (%s)", why)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("hypervisor death was not reported (%s)", why)
	}
}

// During the checkpoint pause window a Check timeout is not a death verdict:
// the monitor must leave the agent alone and must not notify the watcher.
func TestMonitorPauseWindowAgentTimeoutIsNotDeath(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	s, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, nil)

	// Baseline: the monitor checks a healthy agent and reports nothing.
	assert.True(waitForChecks(&a.checksAfterResume, 3, 2*time.Second), "monitor never checked a healthy agent")
	assert.Empty(drainNotifications(ch), "a healthy agent must not be reported")

	// The checkpoint pauses the VM; from here every Check times out.
	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	assert.True(waitForChecks(&a.checksDuringPause, 5, 2*time.Second), "monitor did not keep checking during the pause window")

	// Five pause-window checks timed out: none of that may count.
	assert.Empty(drainNotifications(ch), "a Check timeout during the pause window must not be reported")
	assert.Zero(a.deadCalls.Load(), "the agent must not be marked dead during the pause window")

	// The VM is resumed: checking goes on and still nothing is reported.
	a.paused.Store(false)
	assert.NoError(s.ResumeVM(context.Background()))
	assert.True(waitForChecks(&a.checksAfterResume, 6, 2*time.Second), "monitor did not resume checking after the VM resumed")
	assert.Empty(drainNotifications(ch))
	assert.False(a.deadCalls.Load())
}

// Once the VM is resumed the monitor is back to normal at once: an agent that
// really is gone is reported, without waiting for the next tick.
func TestMonitorAfterResumeDeadAgentIsReported(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	s, ch := newPauseAwareMonitorSandbox(t, a, time.Hour, nil)

	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	a.dead.Store(true)
	a.paused.Store(false)
	assert.NoError(s.ResumeVM(context.Background()))

	// The interval is an hour, so only a check issued on resume can report.
	select {
	case err := <-ch:
		assert.NotNil(err, "a dead agent must be reported after the VM resumed")
	case <-time.After(2 * time.Second):
		t.Fatal("a dead agent was not reported after the VM resumed")
	}
}

// A Check issued inside the pause window can only time out after the VM has
// already been resumed: that late timeout is the leftover of the pause, not a
// verdict on the agent, and it must not be turned into one. The agent is
// healthy again, so nothing is reported and the agent is not marked dead.
func TestMonitorCheckStartedInPauseWindowTimesOutAfterResume(t *testing.T) {
	assert := assert.New(t)
	a := newBlockingPauseAgent()
	s, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, nil)

	// The VM is paused; the first Check the monitor issues while paused is
	// held, as one would be that is waiting out its timeout.
	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	a.holdNext.Store(true)
	assert.True(waitForChecks(&a.started, 1, 2*time.Second), "monitor did not check during the pause window")

	// The VM is resumed while that Check is still pending; the agent is alive.
	a.paused.Store(false)
	assert.NoError(s.ResumeVM(context.Background()))

	// Now the pending Check gives up, long after the window closed.
	close(a.release)
	assert.True(waitForChecks(&a.finished, 1, 2*time.Second), "the pending Check never returned")
	time.Sleep(50 * time.Millisecond)

	assert.Empty(drainNotifications(ch), "a timeout of a Check issued during the pause window must not be reported")
	assert.False(a.deadCalls.Load(), "the agent must not be marked dead for a pause-window Check")
}

// The other way round: a Check that was in flight when the VM was paused. The
// guest stops answering halfway through that round trip, so it times out while
// the VM is still paused, although it was issued before the pause window
// opened. That timeout says as little about the agent as one issued inside the
// window: the VM is resumed, the agent is healthy, and nothing is reported.
func TestMonitorCheckInFlightWhenPausedTimesOutInPauseWindow(t *testing.T) {
	assert := assert.New(t)
	a := newBlockingPauseAgent()
	s, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, nil)

	// Hold the first Check the monitor issues, while the VM is running.
	a.holdNext.Store(true)
	assert.True(waitForChecks(&a.started, 1, 2*time.Second), "monitor did not start a Check while the VM was running")

	// The VM is paused while that Check is in flight.
	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()))

	// That Check now times out, inside the pause window.
	close(a.release)
	assert.True(waitForChecks(&a.finished, 1, 2*time.Second), "the in-flight Check never returned")
	time.Sleep(50 * time.Millisecond)

	assert.Empty(drainNotifications(ch), "a Check that was in flight when the VM was paused must not be reported")
	assert.False(a.deadCalls.Load(), "the agent must not be marked dead for a Check that was in flight when the VM was paused")

	// The VM is resumed and the agent is healthy: still nothing to report.
	a.dead.Store(false)
	a.paused.Store(false)
	assert.NoError(s.ResumeVM(context.Background()))
	assert.True(waitForChecks(&a.checksAfterResume, 3, 2*time.Second), "monitor did not go back to checking after the VM resumed")
	assert.Empty(drainNotifications(ch))
	assert.False(a.deadCalls.Load())
}

// A Check can start before the pause and fail only after the VM is running
// again. Its result must not kill the agent, even though neither endpoint of
// the Check is inside the pause window.
func TestMonitorCheckInFlightWhenPausedTimesOutAfterResume(t *testing.T) {
	a := newBlockingPauseAgent()
	s, ch := newPauseAwareMonitorSandbox(t, a, time.Hour, nil)

	// Drive one Check through the same path as a periodic tick without
	// relying on ticker timing. Only ResumeVM can start a second Check.
	a.holdNext.Store(true)
	done := make(chan struct{})
	go func() {
		defer close(done)
		s.monitor.watchAgent(context.Background())
	}()
	t.Cleanup(func() {
		a.releaseOnce.Do(func() { close(a.release) })
		select {
		case <-done:
		case <-time.After(2 * time.Second):
			t.Error("old Check did not finish during cleanup")
		}
	})
	if !waitForChecks(&a.started, 1, 2*time.Second) {
		t.Fatal("old Check did not start before pause")
	}

	a.paused.Store(true)
	if err := s.PauseVM(context.Background()); err != nil {
		t.Fatalf("pause VM: %v", err)
	}
	a.paused.Store(false)
	if err := s.ResumeVM(context.Background()); err != nil {
		t.Fatalf("resume VM: %v", err)
	}
	if !waitForChecks(&a.checksAfterResume, 1, 2*time.Second) {
		t.Fatal("fresh Check did not reach the running agent while the old Check was blocked")
	}

	// Wait for the monitor verdict, not merely for the fake RPC to return.
	a.releaseOnce.Do(func() { close(a.release) })
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("monitor did not finish handling the old Check")
	}
	assert.Empty(t, drainNotifications(ch), "stale Check must not notify the watcher")
	assert.False(t, a.deadCalls.Load(), "stale Check must not mark the agent dead")
}

// Inside an open pause window the hypervisor is still watched: its process is
// alive while it holds a paused VM, so its death is a real death and is still
// reported, and the agent timeouts going on at the same time must not get in
// the way. (notify() marks the agent dead on any verdict, as it always did;
// the point here is that the verdict happens.)
//
// This uses a Check stub that returns the pause timeout immediately, so the
// periodic loop is not parked in a Check and the next hypervisor look happens
// on the next tick. It verifies that a pause-window agent timeout does not
// swallow the hypervisor verdict; it does not claim that a Check which really
// blocks for its full timeout leaves the hypervisor look un-delayed - the
// periodic loop checks sequentially, as it did before this change.
func TestMonitorPauseWindowHypervisorDeathIsStillReported(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	// A hypervisor that is alive for now.
	h := &deadHypervisor{}
	s, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, h)

	// The checkpoint pauses the VM; every agent Check from here times out.
	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	assert.True(waitForChecks(&a.checksDuringPause, 5, 2*time.Second), "monitor did not keep checking during the pause window")
	assert.Empty(drainNotifications(ch), "the agent timeouts of the pause window must not be reported")

	// The hypervisor process dies.
	h.die.Store(true)

	// It is found by the next tick, 5ms at most, because the stub Check does not
	// park the loop.
	started := time.Now()
	expectHypervisorDeathReport(t, ch, "hypervisor died inside an open pause window")
	assert.Less(time.Since(started), time.Second, "the hypervisor's death must not be delayed by the non-blocking stub Check")
}

// The pause window only excuses the agent. This case states the baseline
// without any pause: a dead hypervisor is reported. It must pass on code that
// has no pause window at all, which is what makes it a control for the others.
func TestMonitorHypervisorDeathIsReported(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	h := &deadHypervisor{}
	_, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, h)
	assert.True(waitForChecks(&a.checksAfterResume, 3, 2*time.Second), "monitor never checked a healthy agent")
	assert.Empty(drainNotifications(ch), "nothing is wrong yet, so nothing may be reported")

	h.die.Store(true)
	expectHypervisorDeathReport(t, ch, "hypervisor died with no pause window")
}

// A pause that fails never opens a pause window, so the monitor keeps judging
// the agent as usual.
func TestSandboxPauseVMFailureKeepsMonitorNormal(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	s, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond,
		&pauseResumeHypervisor{pauseErr: errors.New("PATCH /vm state=Paused: 500")})

	// The guest does not answer, as a paused one would not.
	a.paused.Store(true)
	assert.Error(s.PauseVM(context.Background()), "the hypervisor pause must fail")

	// The periodic loop, and nothing else, has to report this: the interval is
	// 5ms, so a report arrives within the deadline if and only if a failed
	// pause left the monitor judging the agent.
	select {
	case err := <-ch:
		assert.NotNil(err, "a failed pause must not silence the monitor")
	case <-time.After(2 * time.Second):
		t.Fatal("the monitor was silenced by a pause that failed")
	}
}

// A resume that fails still closes the pause window: the VM is not healthy
// then, and the monitor must go back to judging the agent rather than staying
// silent forever.
func TestSandboxResumeVMFailureReleasesMonitor(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	s, ch := newPauseAwareMonitorSandbox(t, a, time.Hour,
		&pauseResumeHypervisor{resumeErr: errors.New("PATCH /vm state=Resumed: 500")})
	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()), "the hypervisor pause must succeed")

	// The agent stops answering for good, independently of the pause. This is
	// set before the resume so that nothing races with the check it triggers.
	a.paused.Store(false)
	a.dead.Store(true)
	assert.Error(s.ResumeVM(context.Background()), "the hypervisor resume must fail")

	// The interval is an hour, so the report below can only come from a check
	// that closing the window asked for itself.
	select {
	case err := <-ch:
		assert.NotNil(err, "a failed resume must not silence the monitor")
	case <-time.After(2 * time.Second):
		t.Fatal("the monitor stayed silent after a resume that failed")
	}
}

// The same late timeout, but the agent really is gone once the VM resumed: the
// monitor must find that out at once instead of waiting for the pending
// pause-window Check to be forgiven and the next tick to come.
func TestMonitorCheckStartedInPauseWindowAgentDeadAfterResume(t *testing.T) {
	assert := assert.New(t)
	a := newBlockingPauseAgent()
	s, ch := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, nil)

	// The periodic loop checks every 5ms. Open the pause window before the
	// loop's first tick (a ticker fires only after one interval, and the
	// monitor was started a moment ago), and have the first Check the loop
	// issues held: the loop then stays parked in it until the test lets go.
	// The first version of this test had an interval of an hour, which made
	// the loop's first Check an hour away: the test could only fail.
	a.paused.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	a.holdNext.Store(true)
	assert.True(waitForChecks(&a.started, 1, 2*time.Second), "the periodic loop did not check inside the pause window")

	// From here on the periodic loop is parked in the held Check, and stays
	// there until the Check is released. Stopping the monitor waits for the
	// loop, so the release has to happen whatever way this test ends, and
	// before the cleanup that stops the monitor: cleanups run last in, first
	// out, and this one is registered after that one. Without it a failing
	// test deadlocks in its own cleanup (seen on 2026-12-02 on the unmodified
	// source: the whole package timed out after 5 minutes).
	t.Cleanup(func() {
		a.releaseOnce.Do(func() { close(a.release) })
		assert.True(waitForChecks(&a.finished, 1, 2*time.Second), "the pending Check never returned")
	})

	// The VM is resumed while that Check is still pending, and the agent is
	// gone. Both are set before the resume, so the check it asks for finds
	// the agent dead for certain.
	a.paused.Store(false)
	a.dead.Store(true)
	assert.NoError(s.ResumeVM(context.Background()))

	// The periodic loop is still parked in the pending Check, so the report
	// below can only come from a check issued on resume, and it must come
	// without waiting for the pending Check to be forgiven.
	select {
	case err := <-ch:
		assert.NotNil(err, "an agent that died with the VM resumed must be reported")
	case <-time.After(2 * time.Second):
		t.Fatal("a dead agent was not reported after the VM resumed")
	}

	// Whether the late timeout of the held Check is reported once more is what
	// TestMonitorCheckStartedInPauseWindowTimesOutAfterResume is about; it is
	// not asserted here, because with the agent dead the periodic loop goes on
	// reporting the death on every tick, as it should. The held Check is
	// released by the cleanup registered above.
}

// pause and resume are paired: after a balanced number of each the monitor is
// back to normal and reports an agent that is really gone.
//
// The agent is dead from the start and the interval is an hour, so every
// report can only come from a check that a resume asked for itself. Closing
// the window without checking would stay silent here until the deadline.
func TestMonitorPauseResumeArePaired(t *testing.T) {
	a := &checkpointScriptAgent{}
	a.dead.Store(true)
	s, ch := newPauseAwareMonitorSandbox(t, a, time.Hour, nil)

	for i := 0; i < 200; i++ {
		assert.NoError(t, s.PauseVM(context.Background()))
		assert.NoError(t, s.ResumeVM(context.Background()))
	}

	select {
	case err := <-ch:
		assert.NotNil(t, err, "after every pause was resumed, an agent that is gone must be reported")
	case <-time.After(2 * time.Second):
		t.Fatal("the monitor stayed suppressed after every pause was resumed")
	}
}

// waitForResumeCheckIdle waits until the extra check started by resume() has
// finished handling its verdict.
func waitForResumeCheckIdle(m *monitor, timeout time.Duration) bool {
	deadline := time.Now().Add(timeout)
	for {
		m.Lock()
		idle := !m.resumeCheckInFlight
		m.Unlock()
		if idle {
			return true
		}
		if time.Now().After(deadline) {
			return false
		}
		time.Sleep(2 * time.Millisecond)
	}
}

// A resume() check that is still in flight when the monitor stops must not
// turn its late failure into a death verdict: stop() means the sandbox is
// being torn down, and notify() drops verdicts once the monitor is not
// running.
func TestMonitorLateResumeCheckAfterStopDoesNotMarkAgentDead(t *testing.T) {
	assert := assert.New(t)
	a := newBlockingPauseAgent()
	s, _ := newPauseAwareMonitorSandbox(t, a, time.Hour, nil)

	a.holdNext.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	assert.NoError(s.ResumeVM(context.Background()))
	if !waitForChecks(&a.started, 1, 2*time.Second) {
		t.Fatal("resume did not start its check")
	}
	t.Cleanup(func() { a.releaseOnce.Do(func() { close(a.release) }) })

	// Stop while the resume check is still parked, then let it fail.
	s.monitor.stop()
	a.releaseOnce.Do(func() { close(a.release) })
	assert.True(waitForChecks(&a.finished, 1, 2*time.Second), "the held Check never returned")
	assert.True(waitForResumeCheckIdle(s.monitor, 2*time.Second), "the late resume check did not finish")

	assert.False(a.deadCalls.Load(), "a verdict arriving after stop must not mark the agent dead")
}

// Repeated pause/resume cycles must not pile up resume() checks while one is
// still in flight.
func TestMonitorResumeChecksDoNotAccumulate(t *testing.T) {
	assert := assert.New(t)
	a := newBlockingPauseAgent()
	s, _ := newPauseAwareMonitorSandbox(t, a, time.Hour, nil)

	a.holdNext.Store(true)
	assert.NoError(s.PauseVM(context.Background()))
	assert.NoError(s.ResumeVM(context.Background()))
	if !waitForChecks(&a.started, 1, 2*time.Second) {
		t.Fatal("resume did not start its check")
	}
	t.Cleanup(func() { a.releaseOnce.Do(func() { close(a.release) }) })

	for i := 0; i < 20; i++ {
		assert.NoError(s.PauseVM(context.Background()))
		assert.NoError(s.ResumeVM(context.Background()))
	}
	time.Sleep(50 * time.Millisecond)
	assert.Equal(int64(1), a.started.Load(), "an in-flight resume check must suppress further resume checks")

	a.releaseOnce.Do(func() { close(a.release) })
	assert.True(waitForChecks(&a.finished, 1, 2*time.Second), "the held Check never returned")
	assert.True(waitForResumeCheckIdle(s.monitor, 2*time.Second), "the resume check did not finish")
}

// Stopping the monitor while a pause window is open must not leave the pause
// state behind: if the monitor is started again, the agent must be judged
// again instead of staying suppressed forever.
func TestMonitorStopResetsPauseWindow(t *testing.T) {
	assert := assert.New(t)
	a := &checkpointScriptAgent{}
	s, _ := newPauseAwareMonitorSandbox(t, a, 5*time.Millisecond, nil)

	assert.NoError(s.PauseVM(context.Background()))
	s.monitor.stop()

	a.dead.Store(true)
	ch, err := s.monitor.newWatcher(context.Background())
	assert.NoError(err)
	select {
	case err := <-ch:
		assert.NotNil(err, "the agent must be judged again after the monitor restarted")
	case <-time.After(2 * time.Second):
		t.Fatal("the pause state outlived stop() and silenced the restarted monitor")
	}
}
