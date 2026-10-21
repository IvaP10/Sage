import Foundation

enum ChatHistorySection: String, CaseIterable {
    case today = "Today"
    case yesterday = "Yesterday"
    case previous7Days = "Previous 7 days"
    case previous30Days = "Previous 30 days"
    case older = "Older"
    case recent = "Recent"

    static func section(for date: Date?, now: Date = .now, calendar: Calendar = .current) -> Self {
        guard let date else { return .recent }
        let today = calendar.startOfDay(for: now)
        let day = calendar.startOfDay(for: date)
        let days = calendar.dateComponents([.day], from: day, to: today).day ?? 0
        switch days {
        case ...0: return .today
        case 1: return .yesterday
        case 2..<7: return .previous7Days
        case 7..<30: return .previous30Days
        default: return .older
        }
    }
}
