// Save sync at the moments an iOS app is backgrounded, ended or asked to "Sync now", each inside
// a UIKit background task.
//
// The `BackgroundTask` type and the lifecycle routing are a Swift rewrite of those in
// ACNH-Universal (MIT), `crates/runtime/src/relay_ios.rs` and
// `crates/runtime/src/platform/unix_main.rs` (commits 79d74d9e and f0606e5c, at
// d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e), as save-relay issue #494 describes them.
//
// Builds without UIKit and without SaveRelayC, so `tests/LifecycleTests.swift` can run it with a
// fake task source and a fake relay. Not yet run on an iPhone or iPad.

import Foundation
#if canImport(UIKit)
import UIKit
#endif

/// Who grants background time.
public protocol BackgroundTaskSource: AnyObject {
    /// Ask for background time. `expiration` is called when the time runs out, and the task must
    /// be ended then. `nil` when none is granted.
    func begin(name: String, expiration: @escaping () -> Void) -> Int?
    func end(_ identifier: Int)
}

#if canImport(UIKit)
/// The real source. Pass `UIApplication.shared`.
public final class UIKitBackgroundTaskSource: BackgroundTaskSource {
    private let application: UIApplication

    public init(application: UIApplication) {
        self.application = application
    }

    public func begin(name: String, expiration: @escaping () -> Void) -> Int? {
        let identifier = application.beginBackgroundTask(withName: name) { expiration() }
        return identifier == .invalid ? nil : identifier.rawValue
    }

    public func end(_ identifier: Int) {
        application.endBackgroundTask(UIBackgroundTaskIdentifier(rawValue: identifier))
    }
}
#endif

/// One background task, ended exactly once, by the work or by the expiration handler, whichever
/// comes first. Off the main thread the end is queued on the main queue and never waited for:
/// the main thread can be parked in a final push.
public final class BackgroundTask {
    private let source: BackgroundTaskSource
    private let lock = NSLock()
    private var identifier: Int?
    private var ended = false

    public init(source: BackgroundTaskSource, name: String) {
        self.source = source
        let granted = source.begin(name: name) { [weak self] in self?.end() }
        lock.lock()
        identifier = granted
        let expiredAlready = ended
        lock.unlock()
        // The handler ran before `begin` returned: it had no identifier to end.
        if expiredAlready { end() }
    }

    public func end() {
        lock.lock()
        let taken = identifier
        identifier = nil
        ended = true
        lock.unlock()
        guard let task = taken else { return }
        if Thread.isMainThread {
            source.end(task)
        } else {
            let source = self.source
            DispatchQueue.main.async { source.end(task) }
        }
    }
}

/// The save-sync calls the lifecycle makes, as `SaveRelay` declares them.
public protocol SaveRelayLifecycleRelay: AnyObject {
    func pull(manifestJson: String?, savesDir: String?, resolve: String?) -> String
    func pullAnyway(manifestJson: String?, savesDir: String?, resolve: String?) -> String
    func checkpoint(manifestJson: String?, savesDir: String?, resolve: String?) -> String
    func push(manifestJson: String?, savesDir: String?, resolve: String?) -> String
    func pushBounded(
        manifestJson: String?,
        savesDir: String?,
        resolve: String?,
        timeoutMs: UInt32
    ) -> String
    func remark(game: String?) -> String
}

#if canImport(SaveRelayC)
extension SaveRelay: SaveRelayLifecycleRelay {}
#endif

/// The lifecycle of one game's save sync. Forward the app's lifecycle notifications to it, pull
/// through it before each Play (`pull`, `pullAnyway`) and call `quit` when the game is quit in
/// the app.
///
/// Every call but the final push runs on one serial worker, in the order it was made; only a pull
/// made from a completion runs at once, after a quit push still queued. So a pull for the next
/// Play always runs after the last game's quit push: run the other way round, the push would take
/// the open-elsewhere mark and the play session away from the game the pull just started.
///
/// It sends only while a game is running: from a pull that left the saves in step with the server
/// until `quit`, `willTerminate` or the next pull. Outside that it calls nothing, so a quit game's
/// open-elsewhere mark is not written back by a later checkpoint.
public final class SaveRelayLifecycle {
    private let relay: SaveRelayLifecycleRelay
    private let tasks: BackgroundTaskSource
    private let game: String
    private let manifestJson: String
    private let savesDir: String
    /// Serial: the sends run here one after another. Not private, so the tests can wait for it.
    let worker = DispatchQueue(label: "save-relay.lifecycle")
    /// Set on this helper's worker only, so a pull made from a completion can tell it is there.
    private let workerKey = DispatchSpecificKey<Bool>()
    private let lock = NSLock()
    private var pulled = false
    /// Pulls called and not yet answered. The gate stays shut until the last of them.
    private var pullsPending = 0
    private var syncing = false
    /// The quit push still queued on the worker. At most one: `quit` queues one only with the gate
    /// open, and every pull that can open it runs after the push queued before it.
    private var queuedQuit: QueuedQuit?

    private final class QueuedQuit {
        let push: () -> Void
        init(push: @escaping () -> Void) { self.push = push }
    }

    /// `game` is the `id` in `manifestJson`.
    public init(
        relay: SaveRelayLifecycleRelay,
        tasks: BackgroundTaskSource,
        game: String,
        manifestJson: String,
        savesDir: String
    ) {
        self.relay = relay
        self.tasks = tasks
        self.game = game
        self.manifestJson = manifestJson
        self.savesDir = savesDir
        worker.setSpecific(key: workerKey, value: true)
    }

    /// Whether a game is running on saves a pull left in step, so backgrounding, ending and
    /// `syncNow` send saves. `false` again after `quit` and `willTerminate`, and from the call of
    /// a pull until it has answered. When pulls overlap, the last one to run decides.
    public var hasPulled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return pulled
    }

    /// `SaveRelay.pull`. Returns its envelope. It runs on the worker, after anything already
    /// queued there (a quit push, a checkpoint), and holds the calling thread until it has
    /// answered: call it off the main thread. It may be called from a `quit` or `syncNow`
    /// completion: it then runs at once, and a quit push still queued is sent just before it, its
    /// completion included.
    public func pull(resolve: String? = nil) -> String {
        beginPull()
        return onWorker {
            self.note(
                self.relay.pull(
                    manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: resolve))
        }
    }

    /// `SaveRelay.pullAnyway` (Play anyway). Ordered and called as `pull` is.
    public func pullAnyway(resolve: String? = nil) -> String {
        beginPull()
        return onWorker {
            self.note(
                self.relay.pullAnyway(
                    manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: resolve))
        }
    }

    /// From `didEnterBackgroundNotification`: checkpoint on the worker inside a background task.
    /// Returns at once.
    public func didEnterBackground() {
        guard hasPulled else { return }
        let task = BackgroundTask(source: tasks, name: "save-relay checkpoint")
        worker.async {
            // Asked again here: a quit or a terminate since then has sent the saves itself, and
            // a checkpoint after it would write the mark back.
            if self.hasPulled {
                _ = self.relay.checkpoint(
                    manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: nil)
            }
            task.end()
        }
    }

    /// From `willEnterForegroundNotification`: on the worker, retry the open-elsewhere mark a
    /// checkpoint could not write back. Returns at once. Does nothing when no game is running:
    /// the mark says the game is open on this device.
    public func willEnterForeground() {
        guard hasPulled else { return }
        worker.async {
            if self.hasPulled { _ = self.relay.remark(game: self.game) }
        }
    }

    /// The game was quit in the app and the app goes on: `push` on the worker inside a background
    /// task, after anything already queued there. From this call on nothing more is sent until the
    /// next successful pull, and a pull made after this call waits for the push. `false` when
    /// nothing is sent (no game was running); otherwise `completion` gets the envelope on the
    /// worker queue.
    @discardableResult
    public func quit(completion: ((String) -> Void)? = nil) -> Bool {
        // Closed and queued under one lock: a pull closes the gate under the same lock before it
        // queues itself, so it lands either before this call (which then sends nothing) or
        // behind the push.
        lock.lock()
        let was = pulled
        pulled = false
        if was {
            let task = BackgroundTask(source: tasks, name: "save-relay quit push")
            let queued = QueuedQuit {
                let envelope = self.relay.push(
                    manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: nil)
                task.end()
                completion?(envelope)
            }
            queuedQuit = queued
            worker.async { self.runQueuedQuit(only: queued) }
        }
        lock.unlock()
        return was
    }

    /// From `applicationWillTerminate`: the final push, on the calling thread, which it holds for
    /// at most about 3 s. It does not queue behind the worker, and nothing is sent after it.
    public func willTerminate() {
        guard closeGate() else { return }
        let task = BackgroundTask(source: tasks, name: "save-relay final push")
        // done, late, taken and an error envelope all end the task: nothing is left to wait for.
        _ = relay.pushBounded(
            manifestJson: manifestJson, savesDir: savesDir, resolve: nil, timeoutMs: 3000)
        task.end()
    }

    /// Sync now: a checkpoint on the worker inside a background task, one at a time. `false` when
    /// it is refused (one is already running, or no game is running); otherwise `completion` gets
    /// the envelope on the worker queue, or `nil` when the checkpoint was not sent: since the call
    /// was accepted the game was quit, the app is ending, or a new pull started. `nil` does not
    /// say the saves were sent: a new pull may have answered `held`, `conflict`, `offline` or an
    /// error and sent nothing.
    @discardableResult
    public func syncNow(completion: ((String?) -> Void)? = nil) -> Bool {
        lock.lock()
        let accepted = pulled && !syncing
        if accepted { syncing = true }
        lock.unlock()
        guard accepted else { return false }
        let task = BackgroundTask(source: tasks, name: "save-relay sync now")
        worker.async {
            // nil, and nothing sent here, when the game was quit, the app is ending or a new pull
            // started since the call was accepted.
            let envelope: String? = self.hasPulled
                ? self.relay.checkpoint(
                    manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: nil)
                : nil
            self.lock.lock()
            self.syncing = false
            self.lock.unlock()
            task.end()
            completion?(envelope)
        }
        return true
    }

    /// Run a pull on the worker and wait for it. Already there (a completion) it cannot wait its
    /// turn, so it runs at once, and a quit push queued before it is brought forward.
    private func onWorker(_ body: () -> String) -> String {
        if DispatchQueue.getSpecific(key: workerKey) == true {
            runQueuedQuit()
            return body()
        }
        return worker.sync(execute: body)
    }

    /// On the worker: send the quit push still queued, once. `only` is the one a worker block was
    /// queued for: a pull from a completion may have sent it already.
    private func runQueuedQuit(only expected: QueuedQuit? = nil) {
        lock.lock()
        guard let quit = queuedQuit, expected == nil || expected === quit else {
            lock.unlock()
            return
        }
        queuedQuit = nil
        lock.unlock()
        quit.push()
    }

    /// A pull was called: stop sending until it, and every other pull called by then, answered.
    private func beginPull() {
        lock.lock()
        pulled = false
        pullsPending += 1
        lock.unlock()
    }

    /// Stop sending. Returns whether sending was on.
    private func closeGate() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        let was = pulled
        pulled = false
        return was
    }

    /// A pull answered: open the gate when its envelope says the saves are in step and no other
    /// pull is still to answer.
    private func note(_ envelope: String) -> String {
        let inStep = Self.inStep(envelope)
        lock.lock()
        pullsPending -= 1
        pulled = inStep && pullsPending == 0
        lock.unlock()
        return envelope
    }

    /// `ok` with an action that leaves this device in step. `offline`, `conflict`, `held` and
    /// every error do not.
    private static func inStep(_ envelope: String) -> Bool {
        guard let object = try? JSONSerialization.jsonObject(with: Data(envelope.utf8)),
              let root = object as? [String: Any],
              root["ok"] as? Bool == true,
              let data = root["data"] as? [String: Any],
              let action = data["action"] as? String
        else { return false }
        return ["noop", "adopted", "pulled", "pushed"].contains(action)
    }
}
