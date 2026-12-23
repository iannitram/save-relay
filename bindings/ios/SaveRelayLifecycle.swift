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

/// The lifecycle of one game's save sync. Keep one for as long as the game is running and forward
/// the app's lifecycle notifications to it.
///
/// Pull through this object (`pull`, `pullAnyway`): nothing is sent until one of them has left
/// the saves in step with the server.
public final class SaveRelayLifecycle {
    private let relay: SaveRelayLifecycleRelay
    private let tasks: BackgroundTaskSource
    private let game: String
    private let manifestJson: String
    private let savesDir: String
    private let worker = DispatchQueue(label: "save-relay.lifecycle")
    private let lock = NSLock()
    private var pulled = false
    private var syncing = false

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
    }

    /// Whether a pull has succeeded, so backgrounding, ending and `syncNow` send saves.
    public var hasPulled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return pulled
    }

    /// `SaveRelay.pull`, on the caller's thread (not the main one). Returns its envelope.
    public func pull(resolve: String? = nil) -> String {
        note(relay.pull(manifestJson: manifestJson, savesDir: savesDir, resolve: resolve))
    }

    /// `SaveRelay.pullAnyway` (Play anyway), on the caller's thread (not the main one).
    public func pullAnyway(resolve: String? = nil) -> String {
        note(relay.pullAnyway(manifestJson: manifestJson, savesDir: savesDir, resolve: resolve))
    }

    /// From `didEnterBackgroundNotification`: checkpoint on the worker inside a background task.
    /// Returns at once.
    public func didEnterBackground() {
        guard hasPulled else { return }
        let task = BackgroundTask(source: tasks, name: "save-relay checkpoint")
        worker.async {
            _ = self.relay.checkpoint(
                manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: nil)
            task.end()
        }
    }

    /// From `willEnterForegroundNotification`: on the worker, retry the open-elsewhere mark a
    /// checkpoint could not write back. Returns at once.
    public func willEnterForeground() {
        worker.async { _ = self.relay.remark(game: self.game) }
    }

    /// From `applicationWillTerminate`: the final push, on the calling thread, which it holds for
    /// at most about 3 s. It does not queue behind the worker.
    public func willTerminate() {
        guard hasPulled else { return }
        let task = BackgroundTask(source: tasks, name: "save-relay final push")
        // done, late, taken and an error envelope all end the task: nothing is left to wait for.
        _ = relay.pushBounded(
            manifestJson: manifestJson, savesDir: savesDir, resolve: nil, timeoutMs: 3000)
        task.end()
    }

    /// Sync now: a checkpoint on the worker inside a background task, one at a time. `false` when
    /// it is refused (one is already running, or nothing has been pulled yet); otherwise
    /// `completion` gets the envelope on the worker queue.
    @discardableResult
    public func syncNow(completion: ((String) -> Void)? = nil) -> Bool {
        lock.lock()
        let accepted = pulled && !syncing
        if accepted { syncing = true }
        lock.unlock()
        guard accepted else { return false }
        let task = BackgroundTask(source: tasks, name: "save-relay sync now")
        worker.async {
            let envelope = self.relay.checkpoint(
                manifestJson: self.manifestJson, savesDir: self.savesDir, resolve: nil)
            self.lock.lock()
            self.syncing = false
            self.lock.unlock()
            task.end()
            completion?(envelope)
        }
        return true
    }

    /// Open the gate when a pull's envelope says the saves are in step.
    private func note(_ envelope: String) -> String {
        if Self.inStep(envelope) {
            lock.lock()
            pulled = true
            lock.unlock()
        }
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
