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
    /// When set, `checkpoint` waits here (10 s at most).
    var gate: DispatchSemaphore?
    var releasedInTime = true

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
    func pull(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("pull")
        return pullEnvelope
    }
    func pullAnyway(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("pullAnyway")
        return pulledEnvelope
    }
    func checkpoint(manifestJson: String?, savesDir: String?, resolve: String?) -> String {
        record("checkpoint")
        if let gate = gate, gate.wait(timeout: .now() + 10) == .timedOut { releasedInTime = false }
        record("checkpoint returned")
        return #"{"ok":true,"command":"push","data":{"action":"pushed"}}"#
    }
    func pushBounded(
        manifestJson: String?, savesDir: String?, resolve: String?, timeoutMs: UInt32
    ) -> String {
        record("pushBounded \(timeoutMs)")
        return pushEnvelope
    }
    func remark(game: String?) -> String {
        record("remark \(game ?? "nil")")
        return #"{"ok":true,"command":"remark","data":{"outcome":"nothing_to_do"}}"#
    }
}

func lifecycle(_ relay: FakeRelay, _ tasks: FakeTasks) -> SaveRelayLifecycle {
    SaveRelayLifecycle(
        relay: relay, tasks: tasks, game: "test-game", manifestJson: "{}", savesDir: "saves")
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
        helper.willTerminate()
        check(!helper.syncNow(), "syncNow before a pull is refused")
        check(helper.pull() == envelope, "pull returns the envelope")
        helper.didEnterBackground()
        helper.willTerminate()
        check(!helper.syncNow(), "syncNow after an unsuccessful pull is refused")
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
    check(tasks.ends.isEmpty, "the task is still open while the checkpoint runs")
    check(!relay.calls.contains("checkpoint returned"), "the call waited for the checkpoint")
    relay.gate!.signal()
    wait("the task ends after the checkpoint") { tasks.ends == [1] }
    check(relay.releasedInTime, "the checkpoint ran on the caller's thread")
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
    }
}

func aSecondSyncNowIsRefusedWhileOneRuns() {
    let relay = FakeRelay(), tasks = FakeTasks()
    relay.gate = DispatchSemaphore(value: 0)
    let helper = lifecycle(relay, tasks)
    _ = helper.pull()
    var answers = 0
    let lock = NSLock()
    let count: (String) -> Void = { _ in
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
    relay.gate!.signal()
    wait("the first syncNow finishes") { answered() == 1 && tasks.ends == [1] }
    relay.gate!.signal()
    check(helper.syncNow(completion: count), "syncNow is accepted again afterwards")
    wait("the next syncNow finishes") { answered() == 2 && tasks.ends == [1, 2] }
    check(tasks.begun == 2, "a refused syncNow begins no task")
}

func foregroundRetriesTheMark() {
    let relay = FakeRelay(), tasks = FakeTasks()
    let helper = lifecycle(relay, tasks)
    helper.willEnterForeground()
    wait("remark runs") { relay.calls == ["remark test-game"] }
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
        foregroundRetriesTheMark()
        print("lifecycle tests passed")
    }
}
