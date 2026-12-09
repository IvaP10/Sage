import SwiftUI

struct FileActivityPresentation {
    let taskID: String
    let cursor: String
    let previous: [String]
    var requestID: String?
    var page: Sage_Ipc_V2_FileActivityPage?
    var error: String?
}

struct SageFileActivityView: View {
    let model: AppModel
    let taskID: String

    var body: some View {
        Group {
            if let state = model.fileActivity, state.taskID == taskID {
                VStack(alignment: .leading, spacing: 10) {
                    if let page = state.page {
                        Text("\(time(page.fromUnixMs)) – \(time(page.beforeUnixMs))")
                            .font(SageTypography.secondary)
                            .foregroundStyle(.secondary)
                        ForEach(page.entries, id: \.actionID) { entry in
                            row(entry)
                            Divider()
                        }
                        if page.entries.isEmpty {
                            Text(page.nextCursor.isEmpty
                                 ? "No verified file changes on this page."
                                 : "Continue to check the rest of this time range.")
                                .font(SageTypography.secondary)
                        }
                        if !state.previous.isEmpty || !page.nextCursor.isEmpty {
                            HStack {
                                Button("Previous", action: model.previousFileActivityPage)
                                    .disabled(state.previous.isEmpty)
                                Button("Next", action: model.nextFileActivityPage)
                                    .disabled(page.nextCursor.isEmpty)
                            }
                            .buttonStyle(SageBorderedButtonStyle())
                        }
                    } else if let error = state.error {
                        Text(verbatim: error).font(SageTypography.secondary)
                        Button("Retry", action: model.refreshFileActivity)
                            .buttonStyle(SageBorderedButtonStyle())
                    } else {
                        ProgressView("Loading file activity…").controlSize(.small)
                    }
                }
            } else {
                Button("View file activity") { model.showFileActivity(taskID: taskID) }
                    .buttonStyle(SageBorderedButtonStyle())
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.bottom, 12)
        .task(id: model.selectedTaskID == taskID) {
            if model.selectedTaskID == taskID, model.fileActivity?.taskID != taskID {
                model.showFileActivity(taskID: taskID)
            }
        }
    }

    private func row(_ entry: Sage_Ipc_V2_FileActivityEntry) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: entry.operation).font(.callout.weight(.medium))
                Text(time(entry.verifiedAtUnixMs))
                    .font(SageTypography.secondary)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 8)
                if entry.undone {
                    Text("Undone").font(SageTypography.secondary).foregroundStyle(.secondary)
                } else if let label = undoLabel(entry.undoState) {
                    Button(label) { model.undo(taskID: entry.sourceTaskID, actionID: entry.actionID) }
                        .buttonStyle(SageBorderedButtonStyle())
                        .accessibilityHint((entry.path as NSString).lastPathComponent)
                }
            }
            if !entry.sourcePath.isEmpty {
                Text(verbatim: "From \(entry.sourcePath)").font(SageTypography.secondary)
            }
            Text(verbatim: entry.path).font(.callout).textSelection(.enabled)
        }
    }

    private func undoLabel(_ state: String) -> String? {
        switch state {
        case "available": "Undo"
        case "prepared": "Retry Undo"
        case "dispatched", "uncertain": "Check Undo"
        default: nil
        }
    }

    private func time(_ millis: Int64) -> String {
        Date(timeIntervalSince1970: Double(millis) / 1_000)
            .formatted(.dateTime.year().month().day().hour().minute().second())
    }
}
