enum TaskTimelineCache {
    static func events<Event>(for taskID: String, in cache: [String: [Event]]) -> [Event] {
        cache[taskID] ?? []
    }
}

struct BoundedTimelineCache<Event> {
    private var eventsByTaskID: [String: [Event]] = [:]
    private var recentTaskIDs: [String] = []
    private let maximumTasks: Int
    private let maximumEventsPerTask: Int

    init(maximumTasks: Int = 16, maximumEventsPerTask: Int = 100) {
        self.maximumTasks = max(1, maximumTasks)
        self.maximumEventsPerTask = max(1, maximumEventsPerTask)
    }

    func events(for taskID: String) -> [Event] {
        eventsByTaskID[taskID] ?? []
    }

    mutating func append(_ event: Event, for taskID: String) {
        var events = eventsByTaskID[taskID] ?? []
        events.insert(event, at: 0)
        if events.count > maximumEventsPerTask {
            events.removeLast(events.count - maximumEventsPerTask)
        }
        eventsByTaskID[taskID] = events

        recentTaskIDs.removeAll { $0 == taskID }
        recentTaskIDs.append(taskID)
        if recentTaskIDs.count > maximumTasks {
            let evictedTaskID = recentTaskIDs.removeFirst()
            eventsByTaskID.removeValue(forKey: evictedTaskID)
        }
    }
}
