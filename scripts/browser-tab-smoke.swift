import Foundation

@main
struct BrowserTabSmoke {
    static func main() {
        precondition(BrowserTabOpening.tabVerificationWindowSeconds > 0)
        precondition(BrowserTabOpening.tabVerificationWindowSeconds <= 15)
        precondition(BrowserTabOpening.accessibilityMessageTimeout(remainingSeconds: 2) == 0.25)
        let shortMessageTimeout = BrowserTabOpening.accessibilityMessageTimeout(remainingSeconds: 0.025)
        precondition(shortMessageTimeout != nil && shortMessageTimeout! <= 0.025)
        let tinyMessageTimeout = BrowserTabOpening.accessibilityMessageTimeout(remainingSeconds: 0.0001)
        precondition(tinyMessageTimeout != nil && tinyMessageTimeout! <= 0.0001)
        precondition(BrowserTabOpening.accessibilityMessageTimeout(remainingSeconds: 0) == nil)
        precondition(BrowserTabOpening.accessibilityMessageTimeout(remainingSeconds: .infinity) == nil)
        precondition(BrowserTabOpening.accessibilityMessageTimeout(remainingSeconds: .nan) == nil)
        let dispatchTime = Date(timeIntervalSince1970: 100)
        let actionDeadline = Date(timeIntervalSince1970: 120)
        precondition(BrowserTabOpening.verificationDeadline(dispatchedAt: dispatchTime, actionDeadline: actionDeadline)
            == dispatchTime.addingTimeInterval(BrowserTabOpening.tabVerificationWindowSeconds))
        precondition(BrowserTabOpening.verificationDeadline(dispatchedAt: dispatchTime, actionDeadline: dispatchTime.addingTimeInterval(0.5))
            == dispatchTime.addingTimeInterval(0.5))
        precondition(BrowserTabOpening.verificationElapsedMilliseconds(dispatchedAtUptime: 100.5, observedAtUptime: 100.75) == 250)
        precondition(BrowserTabOpening.verificationElapsedMilliseconds(dispatchedAtUptime: 100, observedAtUptime: 99) == 0)
        precondition(BrowserTabOpening.verificationElapsedMilliseconds(dispatchedAtUptime: .nan, observedAtUptime: 101) == 0)
        precondition(BrowserTabOpening.isSelectedTab(value: NSNumber(value: true), selected: nil))
        precondition(BrowserTabOpening.isSelectedTab(value: nil, selected: NSNumber(value: true)))
        precondition(!BrowserTabOpening.isSelectedTab(value: NSNumber(value: false), selected: NSNumber(value: false)))
        precondition(!BrowserTabOpening.isSelectedTab(value: nil, selected: "unavailable"))
        for valid in ["https://youtube.com/", "https://example.com/path", "https://example.com/search?q=youtube", "https://example.com/guide#section", "https://8.8.8.8/", "https://[2606:4700:4700::1111]/"] {
            precondition(BrowserTabOpening.destination(valid) != nil, valid)
        }
        for invalid in ["file:///tmp/a", "javascript:alert(1)", "http://example.com/", "https://user:pass@example.com/", "https://example.com:8443/", "https://localhost/", "https://127.0.0.2/", "https://192.168.0.1/", "https://100.100.100.200/", "https://169.254.169.254/", "https://printer.local/", "https://file/", "https://[::1]/", "https://[2001:db8::1]/", "https://example.com/ and do something"] {
            precondition(BrowserTabOpening.destination(invalid) == nil, invalid)
        }
        precondition(BrowserTabOpening.matches(requested: "https://youtube.com/", observed: "https://www.youtube.com"))
        precondition(BrowserTabOpening.matches(requested: "https://example.com/", observed: "https://example.com:443/"))
        for wrong in ["https://youtube.com.evil.com/", "http://youtube.com/", "https://www.youtube.com/watch", "https://www.youtube.com/?x=y"] {
            precondition(!BrowserTabOpening.matches(requested: "https://youtube.com/", observed: wrong), wrong)
        }
        print("Browser contracts passed: exact HTTPS destinations, public address restrictions, batched tab-selection interpretation, deadline-bound Accessibility messages and monotonic post-dispatch timing. No browser action was performed.")
    }
}
