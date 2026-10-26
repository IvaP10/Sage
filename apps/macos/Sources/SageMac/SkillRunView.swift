import Foundation
import SwiftUI

struct SkillParameterFields: View {
    let parameters: [SkillParameterRecord]
    @Binding var values: [String: String]
    @Binding var emptyTextInputs: Set<String>

    var body: some View {
        ForEach(parameters) { parameter in
            VStack(alignment: .leading, spacing: 4) {
                Text(parameter.name).font(.subheadline.weight(.medium))
                if !parameter.description.isEmpty {
                    Text(parameter.description).font(.caption).foregroundStyle(.secondary)
                }
                if parameter.kind == "boolean" {
                    Picker(parameter.name, selection: binding(for: parameter)) {
                        Text("Choose a value").tag("")
                        Text("On").tag("true")
                        Text("Off").tag("false")
                    }.labelsHidden()
                } else {
                    TextField(parameter.kind == "text" ? "Value" : "Number", text: binding(for: parameter))
                        .textFieldStyle(.roundedBorder)
                        .disabled(emptyTextInputs.contains(parameter.name))
                    if parameter.kind == "text" {
                        Toggle("Use empty text", isOn: Binding(
                            get: { emptyTextInputs.contains(parameter.name) },
                            set: { if $0 { emptyTextInputs.insert(parameter.name) } else { emptyTextInputs.remove(parameter.name) } }
                        )).font(.caption)
                    }
                }
            }
        }
    }

    private func binding(for parameter: SkillParameterRecord) -> Binding<String> {
        Binding(
            get: { emptyTextInputs.contains(parameter.name) ? "" : values[parameter.name] ?? parameter.defaultText },
            set: { if !emptyTextInputs.contains(parameter.name) { values[parameter.name] = $0 } }
        )
    }
}

@MainActor
struct SkillRunView: View {
    @Bindable var model: AppModel
    let skill: SkillRecord
    let onDismiss: () -> Void

    @State private var values: [String: String] = [:]
    @State private var emptyTextInputs: Set<String> = []
    @State private var previewRequestID: String?

    private var parameters: [SkillParameterRecord] { skill.parameters ?? [] }

    private var arguments: [String: Any]? {
        SkillInputValues.arguments(parameters: parameters, values: values, emptyTextInputs: emptyTextInputs)
    }

    private var currentPreview: SkillPreviewRecord? {
        guard let preview = model.skillPreview,
              preview.id == skill.id,
              preview.digest == skill.reviewDigestCandidate,
              preview.requestId == previewRequestID,
              previewRequestID != nil else { return nil }
        return preview
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(skill.name).font(.headline)
            Text("Recorded request: \(skill.description)").font(.caption).foregroundStyle(.secondary)
            SkillParameterFields(parameters: parameters, values: $values, emptyTextInputs: $emptyTextInputs)
            if let preview = currentPreview {
                ScrollView {
                    Text(preview.text).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                }.frame(maxHeight: 260)
            }
            Text("Preview shows the proposed steps. Each action checks current access and verifies its result when run.")
                .font(.caption).foregroundStyle(.secondary)
            HStack {
                Button("Cancel", action: onDismiss)
                Spacer()
                Button("Preview steps") {
                    let id = UUID().uuidString.lowercased()
                    guard let json = payload(requestID: id) else { return }
                    previewRequestID = id
                    model.workflow("preview_skill", id: skill.id, json: json)
                }.disabled(arguments == nil)
                Button("Run") {
                    guard let json = payload(requestID: nil) else { return }
                    model.workflow("run_skill", id: skill.id, json: json)
                    onDismiss()
                }.disabled(arguments == nil)
            }
        }.padding(24).frame(width: 540)
            .onChange(of: values) { _, _ in previewRequestID = nil }
            .onChange(of: emptyTextInputs) { _, _ in previewRequestID = nil }
    }

    private func payload(requestID: String?) -> String? {
        guard let arguments else { return nil }
        var value: [String: Any] = ["arguments": arguments, "digest": skill.reviewDigestCandidate]
        if let requestID { value["request_id"] = requestID }
        guard let data = try? JSONSerialization.data(withJSONObject: value, options: [.sortedKeys]) else { return nil }
        return String(decoding: data, as: UTF8.self)
    }
}
