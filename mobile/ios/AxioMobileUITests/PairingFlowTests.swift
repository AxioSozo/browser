import XCTest

final class PairingFlowTests: XCTestCase {
    @MainActor
    func testDemoRoundTrip() {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()

        func button(_ id: String) -> XCUIElement {
            let element = app.buttons[id]
            XCTAssertTrue(element.waitForExistence(timeout: 5), id)
            XCTAssertGreaterThanOrEqual(element.frame.width, 44, id)
            XCTAssertGreaterThanOrEqual(element.frame.height, 44, id)
            return element
        }

        button("pairButton").tap()
        app.buttons["cancelButton"].tap()
        button("pairButton").tap()
        let field = app.textFields["codeField"]
        XCTAssertTrue(field.waitForExistence(timeout: 5))
        field.tap()
        field.typeText("0000")
        app.buttons["confirmPairButton"].tap()
        XCTAssertTrue(app.descendants(matching: .any)["codeError"].waitForExistence(timeout: 5))
        field.tap()
        field.typeText("2468")
        if app.keyboards.firstMatch.exists {
            app.buttons["keyboardDoneButton"].tap()
            XCTAssertTrue(app.keyboards.firstMatch.waitForNonExistence(timeout: 5))
        }
        app.buttons["confirmPairButton"].tap()
        _ = button("unpairButton")
        button("previewButton").tap()
        XCTAssertTrue(app.webViews.firstMatch.staticTexts["De varentuin"].waitForExistence(timeout: 8))
        app.navigationBars.buttons.firstMatch.tap()
        button("unpairButton").tap()
        _ = button("pairButton")
    }
}
