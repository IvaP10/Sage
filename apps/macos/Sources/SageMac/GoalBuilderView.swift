import SwiftUI

struct GoalBuilderView: View {
    @Bindable var model: AppModel
    @Environment(\.dismiss) private var dismiss
    @State private var numberValue = ""
    @State private var toggleValue = ""

    private var selectedCapability: GoalCapabilityOption? {
        model.goalCapabilities.first { $0.id == model.selectedGoalCapabilityID }
    }

    private var numberIsValid: Bool {
        guard let number = Double(numberValue.trimmingCharacters(in: .whitespacesAndNewlines)) else { return false }
        return number.isFinite
    }

    private var canPreview: Bool {
        guard !model.worldModelBusy,
              !model.goalSubmissionNeedsRetry,
              let capability = selectedCapability else { return false }
        if capability.input.valueType == "number" { return numberIsValid }
        return toggleValue == "true" || toggleValue == "false"
    }

    private var resolvedTaskDescription: String {
        guard let capability = selectedCapability else { return "" }
        let input: String
        if capability.input.valueType == "number" {
            input = numberValue.trimmingCharacters(in: .whitespacesAndNewlines)
        } else if toggleValue == "true" {
            input = "on"
        } else if toggleValue == "false" {
            input = "off"
        } else {
            return ""
        }
        return "Set \(capability.label) to \(input)"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 15) {
            Text("Build a goal")
                .font(.system(size: 20, weight: .semibold))
                .accessibilityAddTraits(.isHeader)

            if model.goalSubmissionNeedsRetry {
                retryPanel
            } else {
                systemSelection
                capabilitySelection
                if let capability = selectedCapability {
                    goalInputs(capability)
                }
                if let preview = model.goalPlanPreview {
                    previewPanel(preview)
                }
            }

            if !model.goalStatus.isEmpty {
                HStack(alignment: .top, spacing: 8) {
                    if model.worldModelBusy { ProgressView().controlSize(.small) }
                    Text(model.goalStatus)
                        .font(.system(size: 12))
                        .foregroundStyle(model.goalSubmissionNeedsRetry ? SageTheme.warning : Color.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            Spacer(minLength: 0)
            Divider()
            HStack {
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                    .disabled(model.worldModelBusy)
                Spacer()
                if model.goalSubmissionNeedsRetry {
                    Button("Retry") { model.retryGoalSubmission() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(model.worldModelBusy)
                } else if model.goalPlanPreview == nil {
                    Button("Preview") { previewSelectedGoal() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(!canPreview)
                } else {
                    Button("Start") {
                        model.runPreparedGoal(taskDescription: resolvedTaskDescription)
                    }
                    .help("Review the requested changes before they run.")
                    .keyboardShortcut(.defaultAction)
                    .disabled(model.worldModelBusy || resolvedTaskDescription.isEmpty)
                }
            }
        }
        .padding(24)
        .frame(minWidth: 520, idealWidth: 660, maxWidth: 760, minHeight: 360, idealHeight: 480, maxHeight: 760, alignment: .topLeading)
        .preferredColorScheme(.dark)
        .interactiveDismissDisabled(model.worldModelBusy)
        .onAppear {
            numberValue = ""
            toggleValue = ""
        }
        .onChange(of: model.selectedGoalSystemID) {
            numberValue = ""
            toggleValue = ""
            model.goalSystemSelectionChanged()
        }
        .onChange(of: model.selectedGoalCapabilityID) {
            numberValue = ""
            toggleValue = ""
            model.invalidateGoalPreview()
        }
        .onChange(of: numberValue) { model.invalidateGoalPreview() }
        .onChange(of: toggleValue) { model.invalidateGoalPreview() }
    }

    private var systemSelection: some View {
        HStack(spacing: 10) {
            Picker("Application", selection: $model.selectedGoalSystemID) {
                Text("Choose app").tag("")
                ForEach(model.goalSystems) { system in
                    Text(system.label).tag(system.id)
                }
            }
            .labelsHidden()
            .accessibilityLabel("Application")
            .disabled(model.worldModelBusy || model.goalSystems.isEmpty)

            Button("Load controls") { model.loadGoalCapabilities() }
                .buttonStyle(SageBorderedButtonStyle())
                .disabled(model.worldModelBusy || model.selectedGoalSystemID.isEmpty || model.goalSubmissionNeedsRetry)

            Button {
                model.refreshGoalSystems()
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.plain)
            .help("Refresh discovered application systems")
            .accessibilityLabel("Refresh discovered applications")
            .disabled(model.worldModelBusy || model.goalSubmissionNeedsRetry)
        }
    }

    @ViewBuilder
    private var capabilitySelection: some View {
        if !model.goalCapabilities.isEmpty {
            Picker("Verified control", selection: $model.selectedGoalCapabilityID) {
                ForEach(model.goalCapabilities) { capability in
                    Text(capability.label).tag(capability.id)
                }
            }
            .disabled(model.worldModelBusy || model.goalSubmissionNeedsRetry)
        } else if !model.goalSystems.isEmpty {
            Text("No verified controls available")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    @ViewBuilder
    private func goalInputs(_ capability: GoalCapabilityOption) -> some View {
        VStack(alignment: .leading, spacing: 11) {
            if capability.input.valueType == "number" {
                TextField("Target number", text: $numberValue)
                    .textFieldStyle(.plain).modifier(SageInputSurface())
                    .accessibilityLabel("Target number for \(capability.label)")
            } else {
                Picker("Target state", selection: $toggleValue) {
                    Text("Choose on or off").tag("")
                    Text("On").tag("true")
                    Text("Off").tag("false")
                }
                .accessibilityLabel("Target state for \(capability.label)")
            }
            if !resolvedTaskDescription.isEmpty {
                Text(resolvedTaskDescription)
                    .font(.system(size: 12, weight: .medium))
                    .textSelection(.enabled)
            }
        }
    }

    private func previewPanel(_ preview: GoalPlanPreview) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("\(preview.steps.count) steps", systemImage: "list.number")
                .font(.system(size: 13, weight: .semibold))
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    ForEach(Array(preview.steps.enumerated()), id: \.element.id) { index, step in
                        VStack(alignment: .leading, spacing: 5) {
                            Text("Step \(index + 1): \(step.capabilityLabel)")
                                .font(.system(size: 12.5, weight: .medium))
                            Text("Input: \(step.inputSummary)")
                                .font(.system(size: 11.5))
                                .foregroundStyle(.secondary)
                            Text("Effect: \(step.effects.joined(separator: ", "))")
                                .font(.system(size: 11.5))
                                .foregroundStyle(.secondary)
                            Text("Verification: \(step.verification)")
                                .font(.system(size: 11.5))
                                .foregroundStyle(.secondary)
                            Text("Restoration: \(step.restoration)")
                                .font(.system(size: 11.5))
                                .foregroundStyle(.secondary)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 9))
                    }
                }
            }
            .frame(maxHeight: 150)
        }
        .padding(12)
        .background(SageTheme.inputFill, in: RoundedRectangle(cornerRadius: 11))
        .overlay(RoundedRectangle(cornerRadius: 11).stroke(SageTheme.stroke))
    }

    private var retryPanel: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("Check submission", systemImage: "arrow.triangle.2.circlepath")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(SageTheme.warning)
            Text("Retry sends the original request.")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .background(SageTheme.warning.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
    }

    private func previewSelectedGoal() {
        guard let capability = selectedCapability else { return }
        if capability.input.valueType == "number" {
            guard let number = Double(numberValue.trimmingCharacters(in: .whitespacesAndNewlines)), number.isFinite else { return }
            model.previewGoal(capability: capability, value: .number(number))
        } else if let value = Bool(toggleValue) {
            model.previewGoal(capability: capability, value: .boolean(value))
        }
    }
}
