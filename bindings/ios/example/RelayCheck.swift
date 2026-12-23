import SwiftUI
import Foundation
import Security
import CryptoKit
import Network
import SafariServices

// Test-only host. Credentials are kept in the app's Keychain, never in its documents.
final class CheckCredentials: SaveRelayCredentials {
    private func query(_ account: String) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: "save-relay-relay-check",
         kSecAttrAccount as String: account]
    }
    func secret(for account: String) -> Data? {
        var request = query(account)
        request[kSecReturnData as String] = true
        request[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        guard SecItemCopyMatching(request as CFDictionary, &result) == errSecSuccess else { return nil }
        return result as? Data
    }
    func setSecret(_ secret: String, for account: String) -> Bool {
        let item = query(account)
        let data = Data(secret.utf8)
        let updated = SecItemUpdate(item as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if updated == errSecSuccess { return true }
        guard updated == errSecItemNotFound else { return false }
        var newItem = item
        newItem[kSecValueData as String] = data
        newItem[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        return SecItemAdd(newItem as CFDictionary, nil) == errSecSuccess
    }
    func deleteSecret(for account: String) -> Bool {
        let status = SecItemDelete(query(account) as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }
}

// The callback is synchronous. URLSession runs on a separate delegate queue; never call the core
// on the UI thread. A bounded response is stopped before it can grow past the requested limit.
final class CheckNetwork: SaveRelayNetwork {
    func respond(to request: SaveRelayRequest) -> SaveRelayResponse? {
        CheckTransfer().run(request)
    }
}

// A fresh delegate per request isolates a late timeout callback from later requests.
final class CheckTransfer: NSObject, URLSessionDataDelegate {
    private let lock = NSLock()
    private var bytes = Data()
    private var response: HTTPURLResponse?
    private var failed = false
    private var limit = 0
    private var done = DispatchSemaphore(value: 0)

    func run(_ request: SaveRelayRequest) -> SaveRelayResponse? {
        guard let url = URL(string: request.url), url.scheme == "https" else { return nil }
        bytes = Data(); response = nil; failed = false
        limit = request.maxResponseBytes > 0 ? request.maxResponseBytes : 256 * 1024 * 1024
        done = DispatchSemaphore(value: 0)
        var outbound = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 60)
        outbound.httpMethod = request.method
        for line in request.headers.split(separator: "\n") {
            guard let colon = line.firstIndex(of: ":") else { continue }
            let name = String(line[..<colon]).trimmingCharacters(in: .whitespaces)
            let value = String(line[line.index(after: colon)...]).trimmingCharacters(in: .whitespaces)
            outbound.setValue(value, forHTTPHeaderField: name)
        }
        outbound.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        if !request.body.isEmpty { outbound.httpBody = request.body }
        let session = URLSession(configuration: .ephemeral, delegate: self, delegateQueue: nil)
        let task = session.dataTask(with: outbound)
        task.resume()
        if done.wait(timeout: .now() + 120) == .timedOut { task.cancel(); session.invalidateAndCancel(); return nil }
        session.finishTasksAndInvalidate()
        lock.lock(); defer { lock.unlock() }
        guard !failed, let response = response else { return nil }
        let headers = response.allHeaderFields.compactMap { key, value -> String? in
            guard let name = key as? String else { return nil }
            return "\(name): \(value)"
        }.joined(separator: "\n")
        return SaveRelayResponse(status: UInt16(response.statusCode), headers: headers, body: bytes)
    }
    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        lock.lock(); self.response = response as? HTTPURLResponse; lock.unlock()
        completionHandler(.allow)
    }
    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock(); defer { lock.unlock() }
        if data.count > limit - bytes.count { failed = true; dataTask.cancel(); return }
        bytes.append(data)
    }
    // The core sends requests with redirects off (src/http.rs) and judges a 3xx itself; following
    // one here could rewrite PROPFIND/PUT or carry Authorization to another host.
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        lock.lock(); if error != nil { failed = true }; lock.unlock(); done.signal()
    }
}

// The loopback redirect registered for Dropbox (src/clients.rs, DROPBOX_REDIRECT); a Google
// desktop client accepts any 127.0.0.1 port.
let redirectPort: NWEndpoint.Port = 53710
let redirectURI = "http://127.0.0.1:53710/"

// Waits on the loopback address for the browser to come back with this sign-in's state. Use it
// from the main queue, where it calls back. Nothing of a request is shown or logged.
final class RedirectListener {
    private let state: String
    private let onReady: () -> Void
    private let onRedirect: (String) -> Void
    private let onStop: (String) -> Void
    private var listener: NWListener?
    private var finished = false

    init(state: String, onReady: @escaping () -> Void, onRedirect: @escaping (String) -> Void,
         onStop: @escaping (String) -> Void) {
        self.state = state
        self.onReady = onReady
        self.onRedirect = onRedirect
        self.onStop = onStop
    }

    func start() {
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = NWEndpoint.hostPort(host: "127.0.0.1", port: redirectPort)
        parameters.allowLocalEndpointReuse = true
        do {
            let listener = try NWListener(using: parameters)
            listener.stateUpdateHandler = { [weak self] update in
                guard let self = self, !self.finished else { return }
                switch update {
                case .ready: self.onReady()
                case .waiting(let error), .failed(let error): self.stop("Loopback listener: \(error)")
                default: break
                }
            }
            listener.newConnectionHandler = { [weak self] connection in
                connection.start(queue: .main)
                self?.read(connection, Data())
            }
            self.listener = listener
            listener.start(queue: .main)
            DispatchQueue.main.asyncAfter(deadline: .now() + 15 * 60) { [weak self] in
                self?.stop("Sign-in timed out after 15 minutes")
            }
        } catch {
            stop("Loopback listener: \(error.localizedDescription)")
        }
    }

    func stop(_ reason: String) {
        guard !finished else { return }
        finished = true
        listener?.cancel()
        onStop(reason)
    }

    private func read(_ connection: NWConnection, _ received: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 4096) { [weak self] data, _, complete, error in
            var request = received
            if let data = data { request.append(data) }
            if request.range(of: Data("\r\n\r\n".utf8)) != nil {
                self?.answer(connection, request)
            } else if error != nil || complete || request.count > 16384 {
                connection.cancel()
            } else {
                self?.read(connection, request)
            }
        }
    }

    private func answer(_ connection: NWConnection, _ request: Data) {
        guard !finished, let target = Self.target(of: request, state: state) else {
            reply(connection, "404 Not Found", "This is not the current sign-in.")
            return
        }
        finished = true
        reply(connection, "200 OK", "Return to the app: tap Done.")
        listener?.cancel()
        onRedirect("http://127.0.0.1:\(redirectPort.rawValue)" + target)
    }

    // The request target of a GET that carries this sign-in's state; nil for anything else.
    private static func target(of request: Data, state: String) -> String? {
        let text = String(decoding: request, as: UTF8.self)
        guard let line = text.components(separatedBy: "\r\n").first else { return nil }
        let parts = line.split(separator: " ")
        guard parts.count == 3, parts[0] == "GET" else { return nil }
        let target = String(parts[1])
        guard target.hasPrefix("/?"),
              let items = URLComponents(string: "http://127.0.0.1" + target)?.queryItems,
              items.first(where: { $0.name == "state" })?.value == state else { return nil }
        return target
    }

    private func reply(_ connection: NWConnection, _ status: String, _ words: String) {
        let body = "<!doctype html><meta name=viewport content=\"width=device-width\"><p>\(words)</p>"
        let response = "HTTP/1.1 \(status)\r\nContent-Type: text/html; charset=utf-8\r\n"
            + "Content-Length: \(body.utf8.count)\r\nConnection: close\r\n\r\n" + body
        connection.send(content: Data(response.utf8),
                        completion: .contentProcessed { _ in connection.cancel() })
    }
}

// The sign-in page, shown inside the app so that the app stays in front and keeps listening.
struct SignInPage: Identifiable {
    let id = UUID()
    let url: URL
}

struct SafariPage: UIViewControllerRepresentable {
    let url: URL
    let onDone: () -> Void
    final class Coordinator: NSObject, SFSafariViewControllerDelegate {
        let onDone: () -> Void
        init(onDone: @escaping () -> Void) { self.onDone = onDone }
        func safariViewControllerDidFinish(_ controller: SFSafariViewController) { onDone() }
    }
    func makeCoordinator() -> Coordinator { Coordinator(onDone: onDone) }
    func makeUIViewController(context: Context) -> SFSafariViewController {
        let controller = SFSafariViewController(url: url)
        controller.delegate = context.coordinator
        return controller
    }
    func updateUIViewController(_ controller: SFSafariViewController, context: Context) {}
}

final class CheckModel: ObservableObject {
    @Published var server = ""
    @Published var user = ""
    @Published var password = ""
    @Published var content = "iPhone test save"
    @Published var output = "Ready"
    @Published var busy = false
    @Published var awaitingRedirect = false
    @Published var signInPage: SignInPage?
    private var listener: RedirectListener?
    private let queue = DispatchQueue(label: "relay-check")
    private var relay: SaveRelay?
    private let root: URL

    init() {
        let directory = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("relay-check", isDirectory: true)
        root = directory
    }
    /// The test game of the service that is set up now. Dropbox and Google Drive each get their
    /// own game id and saves folder: what was last synced is recorded per game, not per service,
    /// so one game taken to a second service would answer `conflict` on its first pull there.
    /// Nextcloud (#289) keeps `relay-check` and `saves`. Call on `queue`.
    private func testGame(_ relay: SaveRelay) throws -> (id: String, manifest: String, saves: URL) {
        let status = Self.json(relay.accountStatus())["data"] as? [String: Any]
        let service = status?["service"] as? String
        let suffix = service == "dropbox" || service == "gdrive" ? "-" + (service ?? "") : ""
        let id = "relay-check" + suffix
        let saves = root.appendingPathComponent("saves" + suffix, isDirectory: true)
        try FileManager.default.createDirectory(at: saves, withIntermediateDirectories: true)
        let manifest = #"{"format":1,"id":""# + id
            + #"","name":"Relay Check","saves":{},"saves_from":"launcher","include":["**/*"]}"#
        return (id, manifest, saves)
    }
    // Call on `queue`.
    private func openRelay() throws -> SaveRelay {
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        if relay == nil {
            relay = SaveRelay(home: root.path, data: root.path, config: root.path,
                              credentials: CheckCredentials(), network: CheckNetwork())
        }
        guard let relay = relay else { throw CheckError.initialization }
        return relay
    }
    private static func json(_ envelope: String) -> [String: Any] {
        let object = try? JSONSerialization.jsonObject(with: Data(envelope.utf8))
        return object as? [String: Any] ?? [:]
    }
    func signIn(_ service: String) {
        guard !busy else { return }
        busy = true; output = "Starting sign-in"
        queue.async {
            do {
                let envelope = try self.openRelay().signInStart(
                    service: service, redirectUri: redirectURI,
                    device: "iphone-check", root: "save-relay-ios-check")
                let answer = Self.json(envelope)
                // A successful envelope holds the sign-in URL and its state: never show it.
                guard answer["ok"] as? Bool == true else { return self.show(envelope) }
                guard let data = answer["data"] as? [String: Any],
                      let address = data["url"] as? String, let url = URL(string: address),
                      let state = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                          .queryItems?.first(where: { $0.name == "state" })?.value
                else { return self.show("Test app error: no usable sign-in URL") }
                DispatchQueue.main.async { self.listen(url: url, state: state) }
            } catch { self.show("Test app error: \(error.localizedDescription)") }
        }
    }
    func cancelSignIn() {
        listener?.stop("Sign-in cancelled")
    }
    private func show(_ message: String) {
        DispatchQueue.main.async { self.output = message; self.busy = false }
    }
    private func listen(url: URL, state: String) {
        let listener = RedirectListener(
            state: state,
            onReady: {
                self.output = "Waiting for the sign-in"
                self.signInPage = SignInPage(url: url)
            },
            onRedirect: { redirect in
                self.awaitingRedirect = false
                self.output = "Redirect received, finishing"
                self.finishSignIn(redirect)
            },
            onStop: { reason in
                self.awaitingRedirect = false
                self.signInPage = nil
                self.output = reason
                self.busy = false
            })
        self.listener = listener
        awaitingRedirect = true
        listener.start()
    }
    private func finishSignIn(_ redirect: String) {
        queue.async {
            do {
                let relay = try self.openRelay()
                var envelope = relay.signInFinish(redirectUrl: redirect)
                // The library keeps the pending sign-in for these two, so the same redirect works.
                for _ in 0..<2 {
                    let error = Self.json(envelope)["error"] as? [String: Any]
                    let code = error?["code"] as? String
                    guard code == "server_unreachable" || code == "server_error" else { break }
                    Thread.sleep(forTimeInterval: 3)
                    envelope = relay.signInFinish(redirectUrl: redirect)
                }
                self.show("Redirect arrived at the loopback listener.\n" + envelope + "\n" + relay.accountStatus())
            } catch { self.show("Test app error: \(error.localizedDescription)") }
        }
    }
    func perform(_ operation: String) {
        guard !busy else { return }
        let url = server, account = user, secret = password, text = content
        password = ""; busy = true
        queue.async {
            let message: String
            do {
                let relay = try self.openRelay()
                switch operation {
                case "Setup":
                    message = relay.setup(server: url, user: account, password: secret,
                                          device: "iphone-check", root: "save-relay-ios-check")
                case "Push":
                    let game = try self.testGame(relay)
                    let file = game.saves.appendingPathComponent("check.txt")
                    try Data(text.utf8).write(to: file, options: .atomic)
                    let envelope = relay.push(manifestJson: game.manifest, savesDir: game.saves.path)
                    let hash = SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
                    message = "Game id: " + game.id + "\n" + envelope + "\ncheck.txt SHA-256: " + hash
                default:
                    let game = try self.testGame(relay)
                    let file = game.saves.appendingPathComponent("check.txt")
                    let envelope = relay.pull(manifestJson: game.manifest, savesDir: game.saves.path)
                    if let data = try? Data(contentsOf: file) {
                        let hash = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
                        message = "Game id: " + game.id + "\n" + envelope + "\ncheck.txt SHA-256: " + hash
                    } else { message = "Game id: " + game.id + "\n" + envelope }
                }
            } catch { message = "Test app error: \(error.localizedDescription)" }
            DispatchQueue.main.async { self.output = message; self.busy = false }
        }
    }
    enum CheckError: Error { case initialization }
}

@main
struct RelayCheckApp: App {
    @StateObject private var model = CheckModel()
    var body: some Scene {
        WindowGroup {
            Form {
                Section("Nextcloud test account") {
                    TextField("HTTPS server", text: $model.server).textInputAutocapitalization(.never).autocorrectionDisabled()
                    TextField("User", text: $model.user).textInputAutocapitalization(.never).autocorrectionDisabled()
                    SecureField("App password", text: $model.password)
                    Button("Setup") { model.perform("Setup") }
                }.disabled(model.busy)
                Section("Dropbox / Google Drive") {
                    Button("Sign in to Dropbox") { model.signIn("dropbox") }.disabled(model.busy)
                    Button("Sign in to Google Drive") { model.signIn("gdrive") }.disabled(model.busy)
                    Button("Cancel") { model.cancelSignIn() }.disabled(!model.awaitingRedirect)
                }
                Section("relay-check") {
                    TextField("Contents for next push", text: $model.content)
                    Button("Pull") { model.perform("Pull") }
                    Button("Write and push") { model.perform("Push") }
                }.disabled(model.busy)
                Section("Result") { Text(model.output).textSelection(.enabled) }
            }.fullScreenCover(item: $model.signInPage) { page in
                SafariPage(url: page.url) { model.signInPage = nil }.ignoresSafeArea()
            }
        }
    }
}
