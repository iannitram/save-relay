// SaveRelayLifecycle with a fake task source and a fake relay: a plain program, no XCTest, so CI
// can build it with swiftc and run it. Exits non-zero on the first failed check.

import Foundation

func check(_ condition: Bool, _ what: String) {
    if !condition {
        print("FAIL: \(what)")
        exit(1)
    }
}

/// Run what has been queued on the main queue so far (where background tasks are ended).
func drainMain() {
    var reached = false
    DispatchQueue.main.async { reached = true }
    let deadline = Date().addingTimeInterval(10)
    while !reached && Date() < deadline {
        _ = RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.01))
    }
    check(reached, "the main queue did not run")
}

final class FakeTasks: BackgroundTaskSource {
    private let lock = NSLock()
    private var next = 0
    private var handlers: [Int: () -> Void] = [:]
    private var endedList: [Int] = []
    var expireInsideBegin = false

    var begun: Int { locked { next } }
    var ends: [Int] { locked { endedList } }
    var expirationOfLast: () -> Void { locked { handlers[next]! } }

    private func locked<T>(_ body: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return body()
    }
    func begin(name: String, expiration: @escaping () -> Void) -> Int? {
        let identifier: Int = locked {
            next += 1
            handlers[next] = expiration
            return next
        }
        if expireInsideBegin { expiration() }
        return identifier
    }
    func end(_ identifier: Int) {
        locked { endedList.append(identifier) }
    }
}

let pulledEnvelope = #"{"ok":true,"command":"pull","data":{"action":"pulled"}}"#

final class FakeRelay: SaveRelayLifecycleRelay {
    private let lock = NSLock()
    private var log: [String] = []
    var pullEnvelope = pulledEnvelope
    var pushEnvelope = #"{"ok":true,"command":"push","data":{"state":"done"}}"#
    /// When set, `checkpoint` and `push` wait here (10 s at most).
    var gate: DispatchSemaphore?
    var releasedInTime = true
    /// When set, every send records whether exactly one task was open as it started.
    var tasks: FakeTasks?
    private var openLog: [Bool] = []

    /// One entry for each `checkpoint`, `push` and `pushBounded`, in call order.
    var taskOpenAtEachSend: [Bool] {
        lock.lock()
        defer { lock.unlock() }
        return openLog
    }
    private func noteTask() {
        guard let tasks = tasks else { return }
        let open = tasks.begun - tasks.ends.count == 1
        lock.lock()
        openLog.append(open)
        lock.unlock()
    }

    var calls: [String] {
        lock.lock()
        defer { lock.unlock() }
        return log
    }
    private func record(_ call: String) {
        lock.lock()
        log.append(call)
        lock.unlock()
    }
    /// Runs inside `pull` and `pullAnyway`.
    var duringPull: (() -> Void)?

    func pull(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("pull")
        duringPull?()
        return pullEnvelope
    }
    func pullAnyway(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("pullAnyway")
        duringPull?()
        return pulledEnvelope
    }
    func checkpoint(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("checkpoint")
        noteTask()
        if let gate = gate, gate.wait(timeout: .now() + 10) == .timedOut { releasedInTime = false }
        record("checkpoint returned")
        return #"{"ok":true,"command":"push","data":{"action":"pushed"}}"#
    }
    func pushBounded(
        manifestJson: String?, savesDir: String?, resolve: String?, timeoutMs: UInt32
    ) -> String {
        record("pushBounded \(timeoutMs)")
        noteTask()
        return pushEnvelope
    }
    func push(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("push")
        noteTask()
        if let gate = gate, gate.wait(timeout: .now() + 10) == .timedOut { releasedInTime = false }
        record("push returned")
        return #"{"ok":true,"command":"push","data":{"action":"pushed"}}"#
    }
    func remark(game: String?) -> String {
        record("remark \(game ?? "nil")")
        return #"{"ok":true,"command":"remark","data":{"outcome":"nothing_to_do"}}"#
    }
}

func lifecycle(_ relay: FakeRelay, _ tasks: FakeTasks) -> SaveRelayLifecycle {
    relay.tasks = tasks
    return SaveRelayLifecycle(
        relay: relay, tasks: tasks, game: "test-game", manifestJson: "{}", savesDir: "saves")
}

/// The send named `call` has started and is held at the relay's gate. Run the main queue, where
/// an end made on the worker would land, and check that the task begun for it is still open.
func checkTaskStaysOpen(during call: String, _ relay: FakeRelay, _ tasks: FakeTasks, ended: [Int]) {
    wait("\(call) starts") { relay.calls.last == call }
    drainMain()
    check(relay.calls.last == call, "\(call) is still running")
    check(tasks.ends == ended, "the task was ended while \(call) runs: \(tasks.ends)")
    check(relay.taskOpenAtEachSend.last == true, "no task was open when \(call) started")
}

/// Wait until everything queued on the helper's worker so far has run.
func drainWorker(_ helper: SaveRelayLifecycle) {
    helper.worker.sync {}
}

/// Wait, running the main queue, until `done` holds.
func wait(_ what: String, until done: () -> Bool) {
    let deadline = Date().addingTimeInterval(10)
    while !done() && Date() < deadline {
        _ = RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.01))
    }
    check(done(), what)
}

func taskEndsOnceWhenWorkerAndExpirationRace() {
    let tasks = FakeTasks()
    let rounds = 2000
    for _ in 0..<rounds {
        let task = BackgroundTask(source: tasks, name: "race")
        let expire = tasks.expirationOfLast
        DispatchQueue.concurrentPerform(iterations: 2) { side in
            if side == 0 { task.end() } else { expire() }
        }
    }
    drainMain()
    check(tasks.ends.sorted() == Array(1...rounds), "each task ends exactly once")
}

func expirationBeforeBeginReturnsStillEndsTheTask() {
    let tasks = FakeTasks()
    tasks.expireInsideBegin = true
    let task = BackgroundTask(source: tasks, name: "expired")
    check(tasks.ends == [1], "a task expired inside begin was left open")
    task.end()
    drainMain()
    check(tasks.ends == [1], "a task expired inside begin ends once")
}

func endOffTheMainThreadDoesNotWaitForIt() {
    let tasks = FakeTasks()
    let task = BackgroundTask(source: tasks, name: "parked")
    let returned = DispatchSemaphore(value: 0)
    DispatchQueue.global().async {
        task.end()
        returned.signal()
    }
    // The main thread is parked here, as it is during the final push.
    check(returned.wait(timeout: .now() + 10) == .success, "end waited for the main thread")
    drainMain()
    check(tasks.ends == [1], "the queued end ran")
}

func nothingIsSentBeforeTheFirstPull() {
    let envelopes = [
        #"{"ok":true,"command":"pull","data":{"action":"held"}}"#,
        #"{"ok":true,"command":"pull","data":{"action":"conflict"}}"#,
        #"{"ok":true,"command":"pull","data":{"action":"offline"}}"#,
        #"{"ok":false,"command":"pull","error":{"code":"not_set_up","message":"m"}}"#,
        "",
    ]
    for envelope in envelopes {
        let relay = FakeRelay(), tasks = FakeTasks()
        relay.pullEnvelope = envelope
        let helper = lifecycle(relay, tasks)
        helper.didEnterBackground()
        helper.willEnterForeground()
        check(!helper.quit(), "quit before a pull sends nothing")
        helper.willTerminate()
        check(!helper.syncNow(), "syncNow before a pull is refused")
        check(helper.pull() == envelope, "pull returns the envelope")
        helper.didEnterBackground()
        helper.willEnterForeground()
        check(!helper.quit(), "quit after an unsuccessful pull sends nothing")
        helper.willTerminate()
        check(!helper.syncNow(), "syncNow after an unsuccessful pull is refused")
        drainWorker(helper)
        check(relay.calls == ["pull"], "sent without a successful pull: \(relay.calls)")
        check(tasks.begun == 0, "no background task without a successful pull")
    }
}

func playAnywayOpensTheGate() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    _ = helper.pullAnyway()
    helper.willTerminate()
    check(relay.calls == ["pullAnyway", "pushBounded 3000"], "calls: \(relay.calls)")
}

func backgroundReturnsBeforeTheWorkerFinishes() {
    let relay = FakeRelay(), tasks = FakeTasks()
    relay.gate = DispatchSemaphore(value: 0)
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    helper.didEnterBackground()
    check(tasks.begun == 1, "the task begins before the call returns")
    check(!relay.calls.contains("checkpoint returned"), "the call waited for the checkpoint")
    checkTaskStaysOpen(during: "checkpoint", relay, tasks, ended: [])
    relay.gate!.signal()
    wait("the task ends after the checkpoint") { tasks.ends == [1] }
    check(relay.releasedInTime, "the checkpoint ran on the caller's thread")
    check(relay.taskOpenAtEachSend == [true], "tasks at each send: \(relay.taskOpenAtEachSend)")
}

func terminateEndsTheTaskOnEveryAnswer() {
    let answers = [
        #"{"ok":true,"command":"push","data":{"state":"done"}}"#,
        #"{"ok":true,"command":"push","data":{"state":"late"}}"#,
        #"{"ok":true,"command":"push","data":{"state":"taken"}}"#,
        #"{"ok":false,"command":"push","error":{"code":"io","message":"m"}}"#,
    ]
    for answer in answers {
        let relay = FakeRelay(), tasks = FakeTasks()
        relay.pushEnvelope = answer
        let helper = lifecycle(relay, tasks)
        _ = helper.pull()
        helper.willTerminate()
        // No main queue turn: on the main thread the task is ended before the call returns.
        check(tasks.ends == [1], "terminate left the task open on \(answer)")
        check(relay.calls == ["pull", "pushBounded 3000"], "calls: \(relay.calls)")
        check(relay.taskOpenAtEachSend == [true], "the task was not open during the final push")
    }
}

func aSecondSyncNowIsRefusedWhileOneRuns() {
    let relay = FakeRelay(), tasks = FakeTasks()
    relay.gate = DispatchSemaphore(value: 0)
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    var answers = 0
    let lock = NSLock()
    let count: (String?) -> Void = { envelope in
        check(envelope != nil, "syncNow answered without an envelope")
        lock.lock()
        answers += 1
        lock.unlock()
    }
    let answered: () -> Int = {
        lock.lock()
        defer { lock.unlock() }
        return answers
    }
    check(helper.syncNow(completion: count), "the first syncNow is accepted")
    check(!helper.syncNow(completion: count), "a second syncNow is refused while one runs")
    checkTaskStaysOpen(during: "checkpoint", relay, tasks, ended: [])
    relay.gate!.signal()
    wait("the first syncNow finishes") { answered() == 1 && tasks.ends == [1] }
    check(helper.syncNow(completion: count), "syncNow is accepted again afterwards")
    checkTaskStaysOpen(during: "checkpoint", relay, tasks, ended: [1])
    relay.gate!.signal()
    wait("the next syncNow finishes") { answered() == 2 && tasks.ends == [1, 2] }
    check(tasks.begun == 2, "a refused syncNow begins no task")
    check(relay.taskOpenAtEachSend == [true, true], "tasks: \(relay.taskOpenAtEachSend)")
}

func foregroundRetriesTheMarkOnlyWhileAGameRuns() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    helper.willEnterForeground()
    drainWorker(helper)
    check(relay.calls.isEmpty, "remark before a pull: \(relay.calls)")
    _ = helper.pull()
    helper.willEnterForeground()
    wait("remark runs") { relay.calls == ["pull", "remark test-game"] }
    check(tasks.begun == 0, "remark needs no background task")
}

func quitPushesInsideATaskAndStopsSending() {
    let relay = FakeRelay(), tasks = FakeTasks()
    relay.gate = DispatchSemaphore(value: 0)
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    var answer: String?
    check(helper.quit(completion: { answer = $0 }), "quit after a pull is accepted")
    check(!helper.hasPulled, "the gate is open after quit")
    check(!relay.calls.contains("push returned"), "quit waited for the push")
    checkTaskStaysOpen(during: "push", relay, tasks, ended: [])
    // The game is quit: none of these may send, or the mark would be written back.
    helper.didEnterBackground()
    helper.willEnterForeground()
    helper.willTerminate()
    check(!helper.syncNow(), "syncNow after quit is refused")
    check(!helper.quit(), "a second quit sends nothing")
    relay.gate!.signal()
    wait("the task ends after the push") { tasks.ends == [1] }
    drainWorker(helper)
    check(answer?.contains("pushed") == true, "quit hands the push envelope back")
    check(relay.calls == ["pull", "push", "push returned"], "sent after quit: \(relay.calls)")
    check(tasks.begun == 1, "a task was begun after quit")
    check(relay.releasedInTime, "the push ran on the caller's thread")
}

func quitIsOrderedAfterAQueuedCheckpoint() {
    let relay = FakeRelay(), tasks = FakeTasks()
    relay.gate = DispatchSemaphore(value: 0)
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    helper.didEnterBackground()
    wait("the checkpoint starts") { relay.calls.last == "checkpoint" }
    check(helper.quit(), "quit is accepted while a checkpoint runs")
    relay.gate!.signal()
    relay.gate!.signal()
    wait("both tasks end") { tasks.ends.sorted() == [1, 2] }
    check(
        relay.calls == ["pull", "checkpoint", "checkpoint returned", "push", "push returned"],
        "calls: \(relay.calls)")
    check(relay.taskOpenAtEachSend.count == 2, "sends: \(relay.taskOpenAtEachSend)")
}

func aCheckpointQueuedBeforeTerminateIsNotSentAfterIt() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    // Hold the worker, so the checkpoint and the Sync now are still queued when the app ends.
    let hold = DispatchSemaphore(value: 0)
    helper.worker.async { hold.wait() }
    helper.didEnterBackground()
    var syncAnswers: [String?] = []
    check(helper.syncNow(completion: { syncAnswers.append($0) }), "syncNow is accepted")
    helper.willTerminate()
    hold.signal()
    drainWorker(helper)
    wait("every task ends") { tasks.ends.sorted() == [1, 2, 3] }
    check(relay.calls == ["pull", "pushBounded 3000"], "sent after terminate: \(relay.calls)")
    check(syncAnswers.count == 1 && syncAnswers[0] == nil, "the dropped Sync now answers nil")
    _ = helper.pull()
    check(helper.syncNow(), "the dropped Sync now left syncing set")
    drainWorker(helper)
}

func aLaterPullThatIsNotInStepClosesTheGate() {
    let envelopes = [
        #"{"ok":true,"command":"pull","data":{"action":"held"}}"#,
        #"{"ok":true,"command":"pull","data":{"action":"conflict"}}"#,
        #"{"ok":true,"command":"pull","data":{"action":"offline"}}"#,
        #"{"ok":false,"command":"pull","error":{"code":"io","message":"m"}}"#,
    ]
    for envelope in envelopes {
        let relay = FakeRelay(), tasks = FakeTasks()
        let helper = lifecycle(relay, tasks)
        _ = helper.pull()
        check(helper.hasPulled, "the first pull opens the gate")
        relay.pullEnvelope = envelope
        _ = helper.pull()
        check(!helper.hasPulled, "the gate stayed open after \(envelope)")
        helper.didEnterBackground()
        helper.willEnterForeground()
        check(!helper.quit(), "quit sent after \(envelope)")
        helper.willTerminate()
        check(!helper.syncNow(), "syncNow accepted after \(envelope)")
        drainWorker(helper)
        check(relay.calls == ["pull", "pull"], "sent after \(envelope): \(relay.calls)")
        check(tasks.begun == 0, "a task was begun after \(envelope)")
        relay.pullEnvelope = pulledEnvelope
        _ = helper.pull()
        helper.willTerminate()
        check(relay.calls.last == "pushBounded 3000", "a new pull in step opens the gate again")
    }
}

func theGateIsShutWhileAPullRuns() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    relay.duringPull = { check(!helper.hasPulled, "the gate is open while a new pull runs") }
    _ = helper.pull()
    _ = helper.pullAnyway()
    check(helper.hasPulled, "the pulls in step opened the gate again")
}

/// Start `body` on another thread. The returned semaphore is signalled when it has returned.
func onAnotherThread(_ body: @escaping () -> Void) -> DispatchSemaphore {
    let returned = DispatchSemaphore(value: 0)
    let started = DispatchSemaphore(value: 0)
    Thread.detachNewThread {
        started.signal()
        body()
        returned.signal()
    }
    check(started.wait(timeout: .now() + 10) == .success, "the other thread did not start")
    return returned
}

func theNextPullWaitsForAQueuedQuitPush() {
    for anyway in [false, true] {
        let relay = FakeRelay(), tasks = FakeTasks()
        relay.gate = DispatchSemaphore(value: 0)
        let helper = lifecycle(relay, tasks)
        _ = helper.pull()
        let pullName = anyway ? "pullAnyway" : "pull"
        // A checkpoint is still running when the player quits and taps Play again.
        helper.didEnterBackground()
        wait("the checkpoint starts") { relay.calls.last == "checkpoint" }
        check(helper.quit(), "quit is accepted while a checkpoint runs")
        let returned = onAnotherThread {
            _ = anyway ? helper.pullAnyway() : helper.pull()
        }
        // Time for a pull that does not wait to reach the relay.
        check(returned.wait(timeout: .now() + 0.3) == .timedOut, "the pull did not wait")
        check(relay.calls == ["pull", "checkpoint"], "the pull overtook the quit: \(relay.calls)")
        relay.gate!.signal()
        relay.gate!.signal()
        check(returned.wait(timeout: .now() + 10) == .success, "the pull never returned")
        check(
            relay.calls == [
                "pull", "checkpoint", "checkpoint returned", "push", "push returned", pullName,
            ], "calls: \(relay.calls)")
        check(helper.hasPulled, "the new game's gate is shut")
        check(relay.releasedInTime, "a send was not released")
        wait("both tasks end") { tasks.ends.sorted() == [1, 2] }
    }
}

func aPullFromACompletionRunsAtOnce() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    let done = DispatchSemaphore(value: 0)
    // The completion runs on the worker: a pull that queued itself there would never return.
    check(
        helper.quit(completion: { _ in
            _ = helper.pull()
            _ = helper.pullAnyway()
            done.signal()
        }), "quit is accepted")
    check(done.wait(timeout: .now() + 10) == .success, "a pull from a completion hung")
    check(
        relay.calls == ["pull", "push", "push returned", "pull", "pullAnyway"],
        "calls: \(relay.calls)")
    check(helper.hasPulled, "the pull from the completion opened the gate")
    wait("the task ends") { tasks.ends == [1] }
}

func aPullFromASyncNowCompletionRunsAfterAQueuedQuitPush() {
    for anyway in [false, true] {
        let relay = FakeRelay(), tasks = FakeTasks()
        relay.gate = DispatchSemaphore(value: 0)
        let helper = lifecycle(relay, tasks)
        _ = helper.pull()
        let done = DispatchSemaphore(value: 0)
        check(
            helper.syncNow(completion: { _ in
                _ = anyway ? helper.pullAnyway() : helper.pull()
                done.signal()
            }), "syncNow is accepted")
        wait("the checkpoint starts") { relay.calls.last == "checkpoint" }
        var quitAnswers = 0
        check(helper.quit(completion: { _ in quitAnswers += 1 }), "quit is accepted")
        relay.gate!.signal()
        relay.gate!.signal()
        check(done.wait(timeout: .now() + 10) == .success, "the pull never returned")
        // The worker block the push was queued as must not send it again.
        drainWorker(helper)
        check(
            relay.calls == [
                "pull", "checkpoint", "checkpoint returned", "push", "push returned",
                anyway ? "pullAnyway" : "pull",
            ], "calls: \(relay.calls)")
        check(quitAnswers == 1, "quit answered \(quitAnswers) times")
        check(helper.hasPulled, "the new game's gate is shut")
        wait("both tasks end") { tasks.ends.sorted() == [1, 2] }
        // The next quit is a push of its own.
        relay.gate = nil
        check(helper.quit(), "the next quit is accepted")
        drainWorker(helper)
        check(relay.calls.suffix(2) == ["push", "push returned"], "calls: \(relay.calls)")
    }
}

func theLastOfTwoOverlappingPullsDecides() {
    let held = #"{"ok":true,"command":"pull","data":{"action":"held"}}"#
    for lastIsInStep in [false, true] {
        let relay = FakeRelay(), tasks = FakeTasks()
        let helper = lifecycle(relay, tasks)
        let hold = DispatchSemaphore(value: 0)
        relay.duringPull = {
            // pullAnyway is the first, in step; pull is the second.
            if relay.calls.count == 1 {
                check(hold.wait(timeout: .now() + 10) == .success, "the first pull was not released")
            } else {
                check(!helper.hasPulled, "the gate is open while the second pull runs")
            }
        }
        relay.pullEnvelope = lastIsInStep ? pulledEnvelope : held
        let first = onAnotherThread {
            _ = helper.pullAnyway()
            check(!helper.hasPulled || lastIsInStep, "the first pull opened the gate")
        }
        wait("the first pull starts") { relay.calls == ["pullAnyway"] }
        let second = onAnotherThread { _ = helper.pull() }
        // Time for the second pull to be called and queue behind the first.
        check(second.wait(timeout: .now() + 0.3) == .timedOut, "the second pull did not wait")
        hold.signal()
        check(first.wait(timeout: .now() + 10) == .success, "the first pull never returned")
        check(second.wait(timeout: .now() + 10) == .success, "the second pull never returned")
        check(helper.hasPulled == lastIsInStep, "the gate does not follow the last pull")
        helper.didEnterBackground()
        check(helper.syncNow() == lastIsInStep, "syncNow does not follow the last pull")
        drainWorker(helper)
        check(
            relay.calls.contains("checkpoint") == lastIsInStep,
            "calls after the last pull: \(relay.calls)")
    }
}

func aPullOnOneHelperFromAnothersCompletionGoesToItsOwnWorker() {
    let relayA = FakeRelay(), relayB = FakeRelay(), tasks = FakeTasks()
    let a = lifecycle(relayA, tasks), b = lifecycle(relayB, tasks)
    _ = a.pull()
    _ = b.pull()
    // B's worker is held with a quit push queued behind it.
    let hold = DispatchSemaphore(value: 0)
    b.worker.async { hold.wait() }
    check(b.quit(), "quit on the second helper is accepted")
    let done = DispatchSemaphore(value: 0)
    check(
        a.quit(completion: { _ in
            _ = b.pull()
            done.signal()
        }), "quit on the first helper is accepted")
    check(done.wait(timeout: .now() + 0.3) == .timedOut, "the pull did not wait for its worker")
    check(relayB.calls == ["pull"], "the pull overtook the other helper's quit: \(relayB.calls)")
    hold.signal()
    check(done.wait(timeout: .now() + 10) == .success, "the pull never returned")
    check(relayB.calls == ["pull", "push", "push returned", "pull"], "calls: \(relayB.calls)")
    wait("both tasks end") { tasks.ends.sorted() == [1, 2] }
}

func aSyncNowDroppedByANewPullAnswersNilAndSendsNothing() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    let hold = DispatchSemaphore(value: 0)
    helper.worker.async { hold.wait() }
    var answers: [String?] = []
    check(helper.syncNow(completion: { answers.append($0) }), "syncNow is accepted")
    relay.pullEnvelope = #"{"ok":true,"command":"pull","data":{"action":"offline"}}"#
    let returned = onAnotherThread { _ = helper.pull() }
    wait("the new pull shuts the gate") { !helper.hasPulled }
    hold.signal()
    check(returned.wait(timeout: .now() + 10) == .success, "the pull never returned")
    drainWorker(helper)
    // nil here means "not sent", not "saved": nothing went to the server.
    check(answers.count == 1 && answers[0] == nil, "the dropped Sync now answers nil")
    check(relay.calls == ["pull", "pull"], "sent around an offline pull: \(relay.calls)")
    wait("the task ends") { tasks.ends == [1] }
}

@main
struct LifecycleTests {
    static func main() {
        taskEndsOnceWhenWorkerAndExpirationRace()
        expirationBeforeBeginReturnsStillEndsTheTask()
        endOffTheMainThreadDoesNotWaitForIt()
        nothingIsSentBeforeTheFirstPull()
        playAnywayOpensTheGate()
        backgroundReturnsBeforeTheWorkerFinishes()
        terminateEndsTheTaskOnEveryAnswer()
        aSecondSyncNowIsRefusedWhileOneRuns()
        foregroundRetriesTheMarkOnlyWhileAGameRuns()
        quitPushesInsideATaskAndStopsSending()
        quitIsOrderedAfterAQueuedCheckpoint()
        aCheckpointQueuedBeforeTerminateIsNotSentAfterIt()
        aLaterPullThatIsNotInStepClosesTheGate()
        theGateIsShutWhileAPullRuns()
        theNextPullWaitsForAQueuedQuitPush()
        aPullFromACompletionRunsAtOnce()
        aPullFromASyncNowCompletionRunsAfterAQueuedQuitPush()
        theLastOfTwoOverlappingPullsDecides()
        aPullOnOneHelperFromAnothersCompletionGoesToItsOwnWorker()
        aSyncNowDroppedByANewPullAnswersNilAndSendsNothing()
        print("lifecycle tests passed")
    }
}
