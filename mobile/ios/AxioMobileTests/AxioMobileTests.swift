import XCTest
@testable import AxioMobile

final class DemoPairingTests: XCTestCase {
    func testSanitizeKeepsOnlyDigitsUpToMaxLength() {
        XCTAssertEqual(DemoPairing.sanitize(" 2 4a6-8 "), "2468")
        XCTAssertEqual(DemoPairing.sanitize("12345678"), "123456")
        XCTAssertEqual(DemoPairing.sanitize("٢٤٦٨"), "") // non-ASCII digits are rejected
    }

    func testCheckOutcomes() {
        XCTAssertEqual(DemoPairing.check("2468"), .success)
        XCTAssertEqual(DemoPairing.check(" 2468\n"), .success)
        XCTAssertEqual(DemoPairing.check(""), .empty)
        XCTAssertEqual(DemoPairing.check("abc"), .empty)
        XCTAssertEqual(DemoPairing.check("1234"), .incorrect)
        XCTAssertEqual(DemoPairing.check("24680"), .incorrect)
        XCTAssertNil(DemoPairing.Outcome.success.message)
        XCTAssertNotNil(DemoPairing.Outcome.incorrect.message)
    }

    func testStorePairsOnlyWithCorrectCodeAndUnpairClears() {
        let store = PairingStore()
        XCTAssertFalse(store.isPaired)

        XCTAssertEqual(store.pair(code: "0000"), .incorrect)
        XCTAssertFalse(store.isPaired)

        let now = Date(timeIntervalSince1970: 1_000)
        XCTAssertEqual(store.pair(code: "2468", now: now), .success)
        XCTAssertTrue(store.isPaired)
        XCTAssertEqual(store.pairedAt, now)

        store.unpair()
        XCTAssertFalse(store.isPaired)
        XCTAssertNil(store.pairedAt)
    }
}

final class LocalPagePolicyTests: XCTestCase {
    private let page = URL(fileURLWithPath: "/tmp/App.app/garden.html")

    func testAllowsOnlyTheBundledFile() {
        XCTAssertTrue(LocalPagePolicy.allows(page, onlyFile: page))
        XCTAssertTrue(LocalPagePolicy.allows(URL(string: "file:///tmp/App.app/garden.html#bed")!, onlyFile: page))
        XCTAssertTrue(LocalPagePolicy.allows(URL(fileURLWithPath: "/tmp/App.app/./garden.html"), onlyFile: page))
    }

    func testRejectsEverythingElse() {
        XCTAssertFalse(LocalPagePolicy.allows(nil, onlyFile: page))
        XCTAssertFalse(LocalPagePolicy.allows(URL(string: "https://example.com/")!, onlyFile: page))
        XCTAssertFalse(LocalPagePolicy.allows(URL(string: "about:blank")!, onlyFile: page))
        XCTAssertFalse(LocalPagePolicy.allows(URL(string: "data:text/html,hi")!, onlyFile: page))
        XCTAssertFalse(LocalPagePolicy.allows(URL(fileURLWithPath: "/tmp/App.app/other.html"), onlyFile: page))
        XCTAssertFalse(LocalPagePolicy.allows(URL(fileURLWithPath: "/etc/hosts"), onlyFile: page))
    }
}
