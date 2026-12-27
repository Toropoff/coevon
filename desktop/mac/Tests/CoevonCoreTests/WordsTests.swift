import XCTest

@testable import CoevonCore

final class WordsTests: XCTestCase {
    func testMessagesKeepTheirBoundariesWithWindowsLineEndings() throws {
        for newline in ["\n", "\r\n"] {
            let source = ["# Catalog", "first = Hello", "", "other = Welcome { $name }", "    to the project"].joined(separator: newline)
            let entries = Fluent.read(source)
            XCTAssertEqual(Fluent.fill(try XCTUnwrap(entries["first"]), [], "en"), "Hello")
            XCTAssertEqual(Fluent.fill(try XCTUnwrap(entries["other"]), [("name", .text("Ada"))], "en"), "Welcome Ada\nto the project")
        }
    }

    func testIncompleteChoicesDoNotHideAdjacentMessages() {
        for bad in ["{ $n -> }", "{ $n -> *", "{ $n -> [one] First }", "{ $n -> *[other] Missing end", "{ $n"] {
            let entries = Fluent.read("bad = \(bad)\nnext = Good")
            XCTAssertNil(entries["bad"], bad)
            XCTAssertNotNil(entries["next"], bad)
        }
    }

    func testPluralSelectionCanUseTheMinimumInteger() throws {
        let message = "count = { $n ->\n    [one] One\n   *[other] Many\n}"
        let pieces = try XCTUnwrap(Fluent.read(message)["count"])
        XCTAssertEqual(Fluent.fill(pieces, [("n", .number(.min))], "en"), "Many")
        XCTAssertEqual(Fluent.fill(pieces, [("n", .number(-1))], "en"), "One")
    }

    func testKeysAreNamedAsOnAMac() {
        for (written, said) in [
            ("复制勾选的条目（Ctrl+Shift+C）", "复制勾选的条目（⇧⌘C）"), ("Ctrl+Shift+1 … 9", "⌥⌘1 … 9"), ("Ctrl+Z / Ctrl+Y", "⌘Z / ⇧⌘Z"),
            ("Alt+3", "⌥3"), ("Hold Shift and click", "Hold Shift and click"),
        ] { XCTAssertEqual(Words.macKeys(written), said) }
    }
}
