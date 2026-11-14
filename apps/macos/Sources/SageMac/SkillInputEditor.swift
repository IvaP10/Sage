import Foundation
import SwiftUI

@MainActor
struct SkillInputEditor: View {
    @Bindable var model: AppModel
    let skill: SkillRecord
    let onDismiss: () -> Void
    @State private var name = ""
    @State private var selected: Set<String> = []
    @State private var names: [String: String] = [:]
    @State private var defaults: Set<String> = []

    private var candidates: [SkillParameterCandidateRecord] { skill.parameterCandidates ?? [] }
    private var definition: [String: Any]? {
        SkillInputValues.definition(candidates: candidates, selected: selected, names: names, defaults: defaults)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Reusable inputs").font(.headline)
            TextField("Skill name", text: $name).textFieldStyle(.plain).modifier(SageInputSurface())
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    ForEach(candidates) { candidate in
                        VStack(alignment: .leading, spacing: 6) {
                            Toggle(candidate.label, isOn: Binding(
                                get: { selected.contains(candidate.id) },
                                set: { if $0 { selected.insert(candidate.id) } else { selected.remove(candidate.id) } }
                            ))
                            Text(candidate.valuePreview).font(.caption).foregroundStyle(.secondary)
                                .lineLimit(2).textSelection(.enabled)
                            if selected.contains(candidate.id) {
                                TextField("Input name", text: Binding(
                                    get: { names[candidate.id] ?? "" }, set: { names[candidate.id] = $0 }
                                )).textFieldStyle(.plain).modifier(SageInputSurface())
                                    .help("Start with a letter; use letters, numbers, or underscores. Use the same name for shared values.")
                                Toggle("Use a default value", isOn: Binding(
                                    get: { defaults.contains(candidate.id) },
                                    set: { if $0 { defaults.insert(candidate.id) } else { defaults.remove(candidate.id) } }
                                )).font(.caption)
                                if defaults.contains(candidate.id) {
                                    Text("Default: \(candidate.defaultPreview)").font(.caption).foregroundStyle(.secondary)
                                        .lineLimit(2).textSelection(.enabled)
                                }
                            }
                        }.padding(10).frame(maxWidth: .infinity, alignment: .leading)
                            .background(SageTheme.canvas, in: RoundedRectangle(cornerRadius: 8))
                    }
                }
            }.frame(height: 360)
            HStack {
                Button("Cancel", action: onDismiss)
                Spacer()
                Button("Save draft") {
                    guard var body = definition else { return }
                    body["digest"] = skill.reviewDigestCandidate
                    body["name"] = name.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard let data = try? JSONSerialization.data(withJSONObject: body, options: [.sortedKeys]) else { return }
                    model.workflow("parameterize_skill", id: skill.id, json: String(decoding: data, as: UTF8.self))
                    onDismiss()
                }.disabled(definition == nil || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .help("Save up to 16 inputs, then review the draft before enabling it.")
            }
        }.padding(24).frame(width: 580)
            .onAppear {
                name = skill.name
                for (index, candidate) in candidates.enumerated() {
                    if let parameter = candidate.parameter {
                        selected.insert(candidate.id)
                        names[candidate.id] = parameter
                    } else {
                        let field = candidate.pointer.split(separator: "/").last.map(String.init) ?? "input"
                        names[candidate.id] = (field.first?.isLetter == true ? field : "input") + "_" + String(index + 1)
                    }
                    if candidate.hasDefault { defaults.insert(candidate.id) }
                }
            }
    }
}
