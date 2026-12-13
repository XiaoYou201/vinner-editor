#!/usr/bin/env bash
# Makes Vinner Editor the default app for the given file extensions.
#
#   ./scripts/set_default_editor.sh json jsonl cfg
#
# Undo per extension in Finder: select a file, ⌘I, "Open with", pick another app, "Change All…".
set -euo pipefail

APP="${VINNER_APP:-/Applications/Vinner Editor.app}"

if [[ $# -eq 0 ]]; then
    echo "Usage: $(basename "$0") <extension>..." >&2
    exit 2
fi
if [[ ! -d "${APP}" ]]; then
    echo "Error: ${APP} not found (install it with ./scripts/package_app.sh --install)." >&2
    exit 1
fi

swift - "${APP}" "$@" <<'SWIFT'
import AppKit
import UniformTypeIdentifiers

let args = CommandLine.arguments
let app = URL(fileURLWithPath: args[1])
var failed = false
for raw in args.dropFirst(2) {
    let ext = raw.hasPrefix(".") ? String(raw.dropFirst()) : raw
    guard let type = UTType(filenameExtension: ext) else {
        print(".\(ext): no file type")
        failed = true
        continue
    }
    let done = DispatchSemaphore(value: 0)
    var error: Error?
    NSWorkspace.shared.setDefaultApplication(at: app, toOpen: type) { error = $0; done.signal() }
    while done.wait(timeout: .now()) == .timedOut {
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
    }
    if let error {
        print(".\(ext) (\(type.identifier)): failed: \(error.localizedDescription)")
        failed = true
    } else {
        print(".\(ext) (\(type.identifier)): now opens with \(app.lastPathComponent)")
    }
}
exit(failed ? 1 : 0)
SWIFT
