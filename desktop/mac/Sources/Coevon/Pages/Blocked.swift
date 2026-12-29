// The edits the guard refused the connected coding tools: what they reached for, whether the map or the code joins it to
// what they may change, and letting such a file in.

import CoevonCore

@MainActor enum Blocked {
    struct File: Record {
        var file = "", count = 0
        var ops: [String] = []
        var via: String?
        var canAllow = false
        init() {}
        init(_ json: JSON) {
            file = json.at("file")
            count = json.at("count")
            ops = json.at("ops")
            via = json.at("via")
            canAllow = json.at("canAllow")
        }
    }
    struct Pending: Record {
        var count = 0
        var connectedCount: Int?
        var connected: [File] = []
        var other: [File] = []
        init() {}
        init(_ json: JSON) {
            count = json.at("count")
            connectedCount = json.at("connectedCount")
            connected = json.at("connected")
            other = json.at("other")
        }
    }

    struct Approval: Record {
        var file = "", detail = ""
        init() {}
        init(_ json: JSON) {
            file = json.at("file")
            detail = json.at("detail")
        }
    }
    struct Found: Record {
        var blocked: Pending?
        var widened: [Approval] = []
        var widenedCount = 0
        init() {}
        init(_ json: JSON) {
            blocked = json.at("blocked")
            widened = json.at("widened")
            widenedCount = json.at("widenedCount")
        }
    }

    static func read(_ d: MapData, _ more: [String] = [], reason: String? = nil) async throws -> Found? {
        var args = ["--repo", d.repo, "blocked"] + more
        if reason != nil { args.append("--reason-stdin") }
        let review = Found(try await Engine.query(d.path, args, input: reason))
        return review.blocked == nil && review.widened.isEmpty ? nil : review
    }

    static func card(_ d: MapData, _ review: Found) -> View {
        let cards = col(12)
        if let blocked = review.blocked { cards.add(pending(d, blocked)) }
        if !review.widened.isEmpty {
            let all = col(10, Kit.strong(tr("viewer-widened-title")))
            for file in review.widened {
                all.add(col(2, Kit.mono(file.file).selectable(), Kit.hint(file.detail).selectable()))
            }
            let more = review.widenedCount - review.widened.count
            if more > 0 { all.add(Kit.hint(tr("oneshot-problems-more", ["count": more]))) }
            cards.add(Kit.card(all))
        }
        return cards
    }

    /// All of them, with a button on each file that can be let in.
    private static func pending(_ d: MapData, _ found: Pending) -> View {
        let count = tr("blocked-files", ["count": found.count, "connected": found.connectedCount ?? found.connected.count])
        let clear = Kit.slow(.ghost, "eraser", tr("blocked-clear")) { await change(d, ["--clear"]) }
        let all = col(
            10, Kit.split(col(2, Kit.strong(tr("blocked-title")), Kit.hint(count)), clear.tipped(tr("blocked-clear-tip"))))
        let groups = [("warn", "viewer-blocked-connected", found.connected), ("", "viewer-blocked-other", found.other)]
        for (tone, title, files) in groups where !files.isEmpty {
            all.add(Kit.tone(tone, tr(title)))
            for f in files { all.add(line(d, f)) }
        }
        all.add(Kit.hint(tr("viewer-blocked-note")))
        return Kit.card(all)
    }

    private static func name(of op: String) -> String {
        switch op {
        case "create": return tr("viewer-blocked-create")
        case "delete": return tr("viewer-blocked-delete")
        case "move": return tr("viewer-blocked-move")
        default: return tr("viewer-blocked-edit")
        }
    }

    private static func line(_ d: MapData, _ f: File) -> View {
        var said = [joined(f.ops.map(name)), tr("viewer-blocked-times", ["count": f.count])]
        if let via = f.via { said.append(tr("viewer-blocked-via", ["name": via])) }
        let words = col(2, Kit.mono(f.file), Kit.hint(said.joined(separator: " · ")))
        if !f.canAllow { return words }
        let see = Kit.ghost("arrow.up.forward.square", tr("changes-open-file")) { app.openCode(at: f.file, line: 1) }
        let label = tr("blocked-reason-placeholder")
        let reason = Field(placeholder: label).called(label)
        words.add(reason)
        let allow = Kit.slow(.secondary, "plus", tr("blocked-allow")) {
            let note = reason.trimmed
            return await change(d, ["--allow=" + f.file, "--source=desktop"], allowed: f.file, reason: note.isEmpty ? nil : note)
        }
        return Kit.split(words, row(4, see, allow.tipped(tr("blocked-allow-tip"))))
    }

    /// Changes the limit or the records, and shows what is left.
    private static func change(_ d: MapData, _ what: [String], allowed: String? = nil, reason: String? = nil) async -> Bool {
        do {
            let left = try await read(d, what, reason: reason)
            guard app.data?.path == d.path, app.data?.repo == d.repo else { return true }
            if let allowed { app.message(tr("blocked-allowed", ["file": allowed])) }
            app.pages.changes.set(blocked: left, on: d)
            return true
        } catch {
            app.message(error.said, problem: true)
            return false
        }
    }
}
