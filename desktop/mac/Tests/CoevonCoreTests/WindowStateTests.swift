import Foundation
import XCTest

@testable import CoevonCore

final class WindowStateTests: XCTestCase {
    func testAWindowThatOnlyNavigatesCannotRetargetAnotherDraft() throws {
        var disk: JSON = ["note": "for A2", "sel": ["A2"], "future": true]
        var local = MapState()
        local.view = "flow"
        local.sel = ["A3"]
        disk = try local.merged(over: disk, since: MapState())
        XCTAssertEqual(disk["note"], "for A2")
        XCTAssertEqual(disk["sel"], ["A2"])
        XCTAssertEqual(disk["view"], "flow")
        XCTAssertEqual(disk["future"], true)
        var edited = local
        edited.note = "for A3"
        XCTAssertThrowsError(try edited.merged(over: disk, since: local))
    }

    func testAtomicMergeAndRecoveryInAPrivateDirectory() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("state.json")
        var a = MapState(), b = MapState(), savedA = MapState(), savedB = MapState()
        a.note = "confirmed"
        a.tests["lint"] = SavedTest(program: "lint", args: [], timeout: 30)
        try a.save(to: file, since: &savedA)
        b.tests["test"] = SavedTest(program: "check", args: ["a b"], timeout: 60)
        try b.save(to: file, since: &savedB)
        let data = try XCTUnwrap(readJSON(file.path))
        XCTAssertEqual(data["note"], "confirmed")
        XCTAssertEqual(data["tests"]["lint"]["program"], "lint")
        XCTAssertEqual(data["tests"]["test"]["args"], ["a b"])
        b.note = "conflict"
        XCTAssertThrowsError(try b.save(to: file, since: &savedB))
        XCTAssertEqual(readJSON(file.path), data)
        try Data("{".utf8).write(to: file)
        a.note = "new"
        XCTAssertThrowsError(try a.save(to: file, since: &savedA))
        XCTAssertEqual(try Data(contentsOf: file), Data("{".utf8))
        XCTAssertEqual(savedA.note, "confirmed")
    }
}
