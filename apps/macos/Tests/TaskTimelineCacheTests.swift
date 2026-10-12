struct TimelineEvent: Equatable {
    let id: String
}

@main
struct TaskTimelineCacheTests {
    static func main() {
        let oldDenial = TimelineEvent(id: "old-denial")
        let newAnswer = TimelineEvent(id: "new-answer")
        let cached = [
            "previous-task": [oldDenial],
            "accepted-task": [newAnswer],
        ]

        precondition(
            TaskTimelineCache.events(for: "accepted-task", in: cached) == [newAnswer],
            "Accepting a new task must show its events only"
        )
        precondition(
            TaskTimelineCache.events(for: "task-without-events", in: cached).isEmpty,
            "A task without cached events must not inherit a prior task timeline"
        )
        print("Task timeline cache selection passed.")
    }
}
