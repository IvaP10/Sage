import SwiftUI

struct MemorySettingsView: View {
    @Bindable var model: AppModel
    @State private var search = ""
    @State private var newMemory = ""
    @State private var editing: MemoryRecord?
    @State private var editText = ""
    @State private var deleting: MemoryRecord?
    @State private var managing: Bool

    init(model: AppModel, initiallyManaging: Bool = false) {
        self.model = model
        _managing = State(initialValue: initiallyManaging)
    }

    var body: some View {
        SettingsCard(title: "Memory", systemImage: "brain") {
            Toggle("Use memory", isOn: Binding(get: { model.memoryEnabled }, set: { model.knowledge("configure", enabled: $0) }))
            DisclosureGroup("Manage memories", isExpanded: $managing) {
                VStack(alignment: .leading, spacing: 12) {
                    TextField("Search memories", text: $search).textFieldStyle(.plain).modifier(SageInputSurface())
                    ForEach(model.memories.filter { search.isEmpty || ($0.subject + " " + $0.content).localizedCaseInsensitiveContains(search) }) { memory in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Text(memory.subject).fontWeight(.medium)
                                Text(memory.kind).foregroundStyle(.secondary).font(.caption)
                                Spacer()
                                Toggle("Enabled", isOn: Binding(get: { memory.enabled }, set: { model.knowledge($0 ? "enable" : "disable", id: memory.id) }))
                                    .toggleStyle(.switch).labelsHidden().help("Use this memory")
                                Button("Edit") { editing = memory; editText = memory.content }.disabled(!model.memoryEnabled)
                                Button("Delete", role: .destructive) { deleting = memory }
                            }
                            Text(memory.content).foregroundStyle(.secondary).textSelection(.enabled)
                        }.padding(.vertical, 6)
                        Divider()
                    }
                    if model.memories.isEmpty { Text("No saved memories").foregroundStyle(.secondary) }
                    HStack {
                        TextField("Remember that…", text: $newMemory).textFieldStyle(.plain).modifier(SageInputSurface())
                        Button("Remember") { model.knowledge("remember", content: newMemory); newMemory = "" }
                            .disabled(!model.memoryEnabled || newMemory.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
                .padding(.top, 10)
            }
        }
        .onAppear { model.knowledge("list") }
        .sheet(item: $editing) { memory in
            VStack(alignment: .leading, spacing: 16) {
                Text("Edit memory").font(.headline)
                TextEditor(text: $editText).frame(width: 430, height: 120)
                HStack { Button("Cancel") { editing = nil }; Spacer(); Button("Save") { model.knowledge("edit", id: memory.id, content: editText); editing = nil }.disabled(editText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty) }
            }.padding(24)
        }
        .alert("Delete this memory?", isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } })) {
            Button("Delete", role: .destructive) { if let memory = deleting { model.knowledge("delete", id: memory.id) }; deleting = nil }
            Button("Cancel", role: .cancel) { deleting = nil }
        }
    }
}

struct WorkflowSettingsView: View {
    @Bindable var model: AppModel
    @State private var name = ""
    @State private var request = ""
    @State private var date = Date().addingTimeInterval(3600)
    @State private var recurrence = 0
    @State private var folder = ""
    @State private var workflowName = ""
    @State private var selectedSkills: [String] = []
    @State private var workflowInputs: [String: [String: String]] = [:]
    @State private var workflowEmptyTextInputs: [String: Set<String>] = [:]
    @State private var reviewing: SkillRecord?
    @State private var running: SkillRecord?
    @State private var editingInputs: SkillRecord?
    @State private var forgetting: RoutineRecord?
    @State private var prefixSkillNames: [String: String] = [:]

    private var workflowArguments: [String: Any]? {
        var arguments: [String: Any] = [:]
        for id in selectedSkills {
            guard let skill = model.skills.first(where: { $0.id == id && $0.enabled }),
                  let values = SkillInputValues.arguments(parameters: skill.parameters ?? [], values: workflowInputs[id] ?? [:], emptyTextInputs: workflowEmptyTextInputs[id] ?? []) else { return nil }
            arguments[id] = values
        }
        return arguments
    }

    var body: some View {
        SettingsCard(title: "Automation", systemImage: "bolt") {
            VStack(alignment: .leading, spacing: 10) {
                Toggle("Learn and reuse routines", isOn: Binding(
                    get: { model.routineLearningEnabled },
                    set: { enabled in model.workflow("configure_learning", json: "{\"enabled\":\(enabled)}") }
                )).disabled(!model.memoryEnabled)
                .help("Review a routine after three verified runs. Each run checks access again.")
                if !model.memoryEnabled {
                    Text("Enable memory to learn routines.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                ForEach(model.routines) { routine in
                    VStack(alignment: .leading, spacing: 7) {
                        Text(routine.requests.first ?? "Repeated routine").font(.system(size: 13, weight: .medium))
                            .textSelection(.enabled).lineLimit(2)
                        Text("\(routine.verifiedRuns) verified runs")
                            .font(.caption).foregroundStyle(.secondary)
                        if let evolution = routine.evolution {
                            let unchanged = evolution.unchangedEffectClasses.isEmpty
                                ? "none"
                                : evolution.unchangedEffectClasses.joined(separator: ", ")
                            let added = evolution.addedEffectClasses.isEmpty
                                ? "none"
                                : evolution.addedEffectClasses.joined(separator: ", ")
                            let removed = evolution.removedEffectClasses.isEmpty
                                ? "none"
                                : evolution.removedEffectClasses.joined(separator: ", ")
                            Text("Corrected variation of ‘\(evolution.sourceRequest)’ (\(evolution.sourceVerifiedRuns) source runs).")
                                .font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                            Text("Effects · same: \(unchanged); added: \(added); removed: \(removed)")
                                .font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                        }
                        if !routine.ready {
                            Text("Needs three verified runs")
                                .font(.caption).foregroundStyle(.secondary)
                        } else if !model.routineLearningEnabled {
                            Text("Enable routine learning to review")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        ForEach(Array(routine.steps.enumerated()), id: \.offset) { index, step in
                            Text("\(index + 1). \(step)").font(.caption).textSelection(.enabled)
                        }
                        if !routine.enabled {
                            Button("Review and enable") {
                                let body = try? JSONSerialization.data(withJSONObject: ["digest": routine.reviewDigest])
                                model.workflow("review_routine", id: routine.id, json: body.map { String(decoding: $0, as: UTF8.self) } ?? "")
                            }.disabled(!routine.ready || !model.routineLearningEnabled)
                        } else {
                            Label("Reviewed and ready", systemImage: "checkmark.circle.fill")
                                .font(.caption).foregroundStyle(SageTheme.accent)
                        }
                        Button("Forget routine", role: .destructive) {
                            forgetting = routine
                        }
                    }.padding(12).frame(maxWidth: .infinity, alignment: .leading)
                        .background(SageTheme.canvas, in: RoundedRectangle(cornerRadius: 10))
                }
                ForEach(model.routineFamilies) { family in
                    VStack(alignment: .leading, spacing: 8) {
                        Label("\(family.branches.count) reviewed routines share these steps", systemImage: "arrow.triangle.branch")
                            .font(.system(size: 13, weight: .medium))
                        Label("Common steps", systemImage: "checkmark.circle")
                            .font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        ForEach(Array(family.sharedSteps.enumerated()), id: \.offset) { index, step in
                            Text("\(index + 1). \(step)").font(.caption).textSelection(.enabled)
                        }
                        Label("Different next steps", systemImage: "arrow.turn.down.right")
                            .font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        ForEach(family.branches) { branch in
                            VStack(alignment: .leading, spacing: 4) {
                                HStack(alignment: .firstTextBaseline) {
                                    Text("When you ask")
                                        .font(.caption.weight(.medium)).foregroundStyle(.secondary)
                                    Spacer()
                                    Text("\(branch.verifiedRuns) verified runs")
                                        .font(.caption2).foregroundStyle(.secondary)
                                }
                                Text(branch.requests.joined(separator: " · "))
                                    .font(.caption).textSelection(.enabled)
                                if branch.nextSteps.isEmpty {
                                    Text("No additional steps in this branch.").font(.caption).foregroundStyle(.secondary)
                                } else {
                                    ForEach(Array(branch.nextSteps.enumerated()), id: \.offset) { stepIndex, step in
                                        Text("Then \(stepIndex + 1). \(step)").font(.caption).textSelection(.enabled)
                                    }
                                }
                            }
                            .padding(9).frame(maxWidth: .infinity, alignment: .leading)
                            .background(SageTheme.canvas, in: RoundedRectangle(cornerRadius: 8))
                        }
                        TextField("Name this shared skill", text: Binding(
                            get: { prefixSkillNames[family.id] ?? "" },
                            set: { prefixSkillNames[family.id] = $0 }
                        )).textFieldStyle(.plain).modifier(SageInputSurface())
                        Button("Create draft for review") {
                            let body = try? JSONSerialization.data(withJSONObject: ["digest": family.reviewDigest])
                            model.workflow(
                                "synthesize_skill",
                                id: family.id,
                                name: prefixSkillNames[family.id] ?? "",
                                json: body.map { String(decoding: $0, as: UTF8.self) } ?? ""
                            )
                            prefixSkillNames[family.id] = ""
                        }
                        .disabled((prefixSkillNames[family.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                    .padding(12).frame(maxWidth: .infinity, alignment: .leading)
                    .background(SageTheme.canvas, in: RoundedRectangle(cornerRadius: 10))
                }
            }
            ForEach(model.skills) { skill in
                HStack {
                    Toggle(skill.name, isOn: Binding(get: { selectedSkills.contains(skill.id) }, set: { enabled in
                        if enabled { selectedSkills.append(skill.id) } else { selectedSkills.removeAll { $0 == skill.id } }
            }))
            .toggleStyle(.checkbox)
            .disabled(!skill.enabled)
                    if (skill.skillRevision ?? 1) > 1 {
                        Text("Version \(skill.skillRevision ?? 1)").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    if skill.enabled { Button("Run…") { running = skill } }
                    else if skill.sourcePaused {
                        Label("Paused: review source routines", systemImage: "pause.circle")
                            .font(.caption).foregroundStyle(.secondary)
                    } else { Button("Review draft") { reviewing = skill } }
                    Button("Inputs…") { editingInputs = skill }
                        .disabled(skill.parameterEditingComplete == false || (skill.parameterCandidates ?? []).isEmpty)
                    Button("Delete", role: .destructive) { model.workflow("delete_skill", id: skill.id) }
                }
            }
            if !model.skills.isEmpty {
                ForEach(Array(selectedSkills.enumerated()), id: \.element) { index, id in
                    if let skill = model.skills.first(where: { $0.id == id }) {
                        VStack(alignment: .leading, spacing: 8) {
                            HStack {
                                Text("\(index + 1). \(skill.name)").font(.subheadline.weight(.medium))
                                Spacer()
                                Button("Move up") { selectedSkills.swapAt(index, index - 1) }.disabled(index == 0)
                                Button("Move down") { selectedSkills.swapAt(index, index + 1) }.disabled(index + 1 == selectedSkills.count)
                            }
                            SkillParameterFields(parameters: skill.parameters ?? [], values: Binding(
                                get: { workflowInputs[id] ?? [:] },
                                set: { workflowInputs[id] = $0 }
                            ), emptyTextInputs: Binding(
                                get: { workflowEmptyTextInputs[id] ?? [] },
                                set: { workflowEmptyTextInputs[id] = $0 }
                            ))
                        }.padding(10).background(SageTheme.canvas, in: RoundedRectangle(cornerRadius: 8))
                    }
                }
                HStack {
                    TextField("Workflow name", text: $workflowName).textFieldStyle(.plain).modifier(SageInputSurface())
                    Button("Create workflow") {
                        guard let workflowArguments else { return }
                        let value: [String: Any] = ["id": UUID().uuidString.lowercased(), "name": workflowName, "skill_ids": selectedSkills, "skill_arguments": workflowArguments, "enabled": true]
                        if let data = try? JSONSerialization.data(withJSONObject: value) { model.workflow("save_workflow", json: String(decoding: data, as: UTF8.self)); workflowName = ""; selectedSkills = []; workflowInputs = [:]; workflowEmptyTextInputs = [:] }
                    }.disabled(selectedSkills.isEmpty || workflowName.isEmpty || workflowArguments == nil)
                }
            }
            ForEach(model.workflows) { workflow in
                HStack {
                    Text(workflow.name)
                    if workflow.sourcePaused { Text("Paused: review source routines").font(.caption).foregroundStyle(.secondary) }
                    Spacer()
                    Button("Run") { model.workflow("run_workflow", id: workflow.id) }.disabled(!workflow.enabled)
                    Button("Delete", role: .destructive) { model.workflow("delete_workflow", id: workflow.id) }
                }
            }
            if !model.schedules.isEmpty { Divider() }
            ForEach(model.schedules) { schedule in
                VStack(alignment: .leading) {
                    HStack { Text(schedule.name); Text(schedule.enabled ? "Scheduled" : "Inactive").foregroundStyle(.secondary); Spacer(); Button("Delete", role: .destructive) { model.workflow("delete_schedule", id: schedule.id) } }
                    Text(schedule.request).foregroundStyle(.secondary)
                    if let error = schedule.lastError { Text(error).foregroundStyle(.red) }
                    if schedule.sourcePaused { Text("Paused: review source routines before scheduling again.").font(.caption).foregroundStyle(.secondary) }
                }
            }
            DisclosureGroup("Schedule a task") {
                VStack(alignment: .leading, spacing: 12) {
                    TextField("Task name", text: $name).textFieldStyle(.plain).modifier(SageInputSurface())
                    TextField("What should happen?", text: $request).textFieldStyle(.plain).modifier(SageInputSurface())
                    DatePicker("Start", selection: $date)
                    Picker("Repeat", selection: $recurrence) {
                        Text("Once").tag(0); Text("Hourly").tag(3600); Text("Daily").tag(86400); Text("Weekly").tag(-1)
                    }
                    TextField("Watch a folder (optional)", text: $folder).textFieldStyle(.plain).modifier(SageInputSurface())
                    Text("Expires after 30 days or 100 runs. Uses approved folder access.")
                        .font(.caption).foregroundStyle(.secondary)
                    Button("Schedule") { model.schedule(name: name, request: request, date: date, interval: recurrence, folder: folder); name = ""; request = ""; folder = "" }
                        .disabled(name.isEmpty || request.isEmpty)
                }
                .padding(.top, 10)
            }
        }
        .onAppear { model.workflow("list") }
        .onChange(of: model.skills.map(\.id)) { _, ids in
            selectedSkills.removeAll { !ids.contains($0) }
            workflowInputs = workflowInputs.filter { ids.contains($0.key) }
            workflowEmptyTextInputs = workflowEmptyTextInputs.filter { ids.contains($0.key) }
        }
        .sheet(item: $reviewing) { skill in
            VStack(alignment: .leading, spacing: 16) {
                Text(skill.name).font(.headline)
                Text("Review the saved steps. Each run still needs permission for its resources and effects.")
                ScrollView { Text(skill.preview).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading) }.frame(width: 520, height: 320)
                HStack {
                    Button("Cancel") { reviewing = nil }; Spacer()
                    Button("Enable skill") {
                        if let data = try? JSONSerialization.data(withJSONObject: ["digest": skill.reviewDigestCandidate]) {
                            model.workflow("review_skill", id: skill.id, json: String(decoding: data, as: UTF8.self))
                        }
                        reviewing = nil
                    }
                }
            }.padding(24)
        }
        .sheet(item: $running) { skill in
            SkillRunView(model: model, skill: skill) { running = nil }
        }
        .sheet(item: $editingInputs) { skill in
            SkillInputEditor(model: model, skill: skill) { editingInputs = nil }
        }
        .alert("Forget this routine?", isPresented: Binding(
            get: { forgetting != nil },
            set: { if !$0 { forgetting = nil } }
        )) {
            Button("Forget routine", role: .destructive) {
                if let routine = forgetting { model.workflow("forget_routine", id: routine.id) }
                forgetting = nil
            }
            Button("Cancel", role: .cancel) { forgetting = nil }
        } message: {
            Text("This removes the observed examples and your review from this device.")
        }
    }
}
