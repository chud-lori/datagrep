import AppKit
import Foundation

/// Installs a release with that release's own install.sh, then relaunches the app.
@MainActor
final class UpdateInstaller: ObservableObject {
    static let shared = UpdateInstaller()

    enum Phase: Equatable {
        case idle
        case running(version: String, status: String)
        case failed(String)
    }

    @Published private(set) var phase: Phase = .idle

    static let logURL = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("datagrep/update.log")

    private init() {}

    var isRunning: Bool {
        if case .running = phase { return true }
        return false
    }

    /// The tag comes from the network, so only a plain vMAJOR.MINOR.PATCH may reach a URL or an argument.
    static func releaseTag(_ manifest: UpdateManifest) -> String? {
        let tag = manifest.tag
        let plain = tag.range(of: #"^v[0-9]{1,4}\.[0-9]{1,4}\.[0-9]{1,4}$"#, options: .regularExpression)
        return plain == nil ? nil : tag
    }

    func install(_ manifest: UpdateManifest) {
        guard !isRunning else { return }
        guard let tag = Self.releaseTag(manifest) else {
            phase = .failed("the release manifest names an unexpected tag")
            return
        }
        let version = UpdateCheck.normalize(manifest.version)
        phase = .running(version: version, status: "Downloading the installer…")

        // Pinned to the tag, so a later change on main cannot alter what this release installs.
        let scriptURL = URL(
            string: "https://raw.githubusercontent.com/chud-lori/datagrep/\(tag)/install.sh")!
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForResource = 30
        let session = URLSession(configuration: config)
        session.dataTask(with: scriptURL) { data, response, error in
            let ok = (response as? HTTPURLResponse).map { (200..<300).contains($0.statusCode) } ?? false
            let script = (error == nil && ok) ? data : nil
            DispatchQueue.main.async {
                guard let script, script.starts(with: Data("#!".utf8)) else {
                    self.phase = .failed("could not download the installer for \(tag)")
                    return
                }
                self.run(script: script, tag: tag, version: version)
            }
            session.finishTasksAndInvalidate()
        }.resume()
    }

    private func run(script: Data, tag: String, version: String) {
        let files = FileManager.default
        let dir = files.temporaryDirectory.appendingPathComponent("datagrep-update-\(UUID().uuidString)")
        let scriptPath = dir.appendingPathComponent("install.sh")
        let log: FileHandle
        do {
            try files.createDirectory(at: dir, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
            try script.write(to: scriptPath)
            try files.createDirectory(
                at: Self.logURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            files.createFile(atPath: Self.logURL.path, contents: nil)
            log = try FileHandle(forWritingTo: Self.logURL)
        } catch {
            phase = .failed("could not prepare the installer: \(error.localizedDescription)")
            return
        }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/bash")
        process.arguments = [scriptPath.path, "--app", "--version", tag]
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = pipe

        let output = InstallerOutput(log: log)
        pipe.fileHandleForReading.readabilityHandler = { handle in
            let chunk = handle.availableData
            guard !chunk.isEmpty else { return }
            if let latest = output.consume(chunk) {
                DispatchQueue.main.async {
                    if self.isRunning { self.phase = .running(version: version, status: latest) }
                }
            }
        }
        process.terminationHandler = { finished in
            pipe.fileHandleForReading.readabilityHandler = nil
            let installed = output.finish(pipe.fileHandleForReading.readDataToEndOfFile())
            try? FileManager.default.removeItem(at: dir)
            let status = finished.terminationStatus
            DispatchQueue.main.async {
                if status == 0 {
                    self.relaunch(installed ?? Bundle.main.bundlePath)
                } else {
                    self.phase = .failed("the installer exited with status \(status)")
                }
            }
        }

        do {
            try process.run()
        } catch {
            try? log.close()
            phase = .failed("could not start the installer: \(error.localizedDescription)")
        }
    }

    /// A detached shell waits for this process to exit, then opens the new bundle; it gives up after 30 s.
    private func relaunch(_ appPath: String) {
        let waiter = Process()
        waiter.executableURL = URL(fileURLWithPath: "/bin/sh")
        waiter.arguments = [
            "-c",
            #"i=0; while /bin/kill -0 "$1" 2>/dev/null && [ "$i" -lt 150 ]; do sleep 0.2; i=$((i+1)); done; /bin/kill -0 "$1" 2>/dev/null || /usr/bin/open "$2""#,
            "datagrep-relaunch", String(getpid()), appPath,
        ]
        do {
            try waiter.run()
        } catch {
            phase = .failed("updated, but could not relaunch: quit and reopen datagrep")
            return
        }
        NSApp.terminate(nil)
    }

    func showLog() {
        NSWorkspace.shared.open(Self.logURL)
    }
}

/// Copies installer output to the log and tracks its lines; the pipe and termination handlers run on different threads.
private final class InstallerOutput: @unchecked Sendable {
    private let lock = NSLock()
    private let log: FileHandle
    private var pending = ""
    private var installedApp: String?
    private var closed = false

    init(log: FileHandle) { self.log = log }

    /// Returns the last complete non-empty line in this chunk, if any.
    func consume(_ data: Data) -> String? {
        lock.lock()
        defer { lock.unlock() }
        // Writing to a closed FileHandle raises, so a chunk arriving after finish is dropped.
        guard !closed else { return nil }
        log.write(data)
        pending += String(decoding: data, as: UTF8.self)
        var parts = pending.components(separatedBy: "\n")
        pending = parts.removeLast()
        var latest: String?
        for line in parts {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            guard !trimmed.isEmpty else { continue }
            if trimmed.hasPrefix("Installed /"), trimmed.hasSuffix(".app") {
                installedApp = String(trimmed.dropFirst("Installed ".count))
            }
            latest = trimmed
        }
        return latest
    }

    /// Takes the last bytes, closes the log, and returns the app path install.sh reported.
    func finish(_ data: Data) -> String? {
        _ = consume(data)
        lock.lock()
        defer { lock.unlock() }
        closed = true
        try? log.close()
        return installedApp
    }
}
