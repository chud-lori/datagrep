import AppKit
import SwiftUI

struct UpdateNoticeView: View {
    @ObservedObject private var check = UpdateCheck.shared
    @ObservedObject private var installer = UpdateInstaller.shared

    var body: some View {
        Group {
            if let manifest = check.available {
                card(manifest)
            }
        }
        .onAppear { check.checkOnLaunchIfEnabled() }
    }

    private func card(_ manifest: UpdateManifest) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "arrow.down.circle")
                .foregroundStyle(Color.accentColor)
            switch installer.phase {
            case .idle:
                Text("datagrep \(UpdateCheck.normalize(manifest.version)) is available")
                    .font(.callout)
                    .lineLimit(1)
                    .fixedSize()
                Button("Update") { installer.install(manifest) }
                    .controlSize(.small)
                    .help("Install \(UpdateCheck.normalize(manifest.version)) with its own install.sh, then relaunch")
                Button("View release") { open(manifest) }
                    .buttonStyle(.link)
                    .font(.callout)
                    .fixedSize()
            case .running(let version, let status):
                ProgressView()
                    .controlSize(.small)
                VStack(alignment: .leading, spacing: 1) {
                    Text("Updating to \(version)…")
                        .font(.callout)
                    Text(status)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .frame(maxWidth: 320, alignment: .leading)
            case .failed(let reason):
                Text("Update failed: \(reason)")
                    .font(.callout)
                    .foregroundStyle(.red)
                    .lineLimit(2)
                    .frame(maxWidth: 320, alignment: .leading)
                Button("Show log") { installer.showLog() }
                    .buttonStyle(.link)
                    .font(.callout)
                    .fixedSize()
                Button("Retry") { installer.install(manifest) }
                    .controlSize(.small)
            }
            Menu {
                Button("Skip this version") { check.skip(manifest) }
                Button("Turn off update checks") {
                    UpdatePrefs.checkOnLaunch = false
                    check.dismiss()
                }
            } label: {
                Image(systemName: "ellipsis.circle")
                    .foregroundStyle(.secondary)
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .help("Skip this version, or turn update checks off")
            .disabled(installer.isRunning)
            Button {
                check.dismiss()
            } label: {
                Image(systemName: "xmark")
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.borderless)
            .help("Dismiss (until the next launch)")
            .disabled(installer.isRunning)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
        )
        .shadow(color: .black.opacity(0.18), radius: 12, y: 4)
        .padding(16)
    }

    private func open(_ manifest: UpdateManifest) {
        let url =
            manifest.releaseURL
            ?? URL(string: "https://github.com/chud-lori/datagrep/releases")!
        NSWorkspace.shared.open(url)
    }
}

struct UpdateSettingsView: View {
    @State private var enabled = UpdatePrefs.checkOnLaunch

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Check for updates at launch", isOn: $enabled)
                .onChange(of: enabled) { _, newValue in
                    UpdatePrefs.checkOnLaunch = newValue
                }
            Text(
                """
                One GET of a static JSON file \
                (chud-lori.github.io/datagrep/latest.json), once per launch, \
                only to compare version numbers. No telemetry, no identifiers, \
                nothing about you or your databases. Nothing is downloaded or \
                installed until you click Update. Turn this off for zero \
                outbound traffic.
                """
            )
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
        }
    }
}
