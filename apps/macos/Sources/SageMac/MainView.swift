import SwiftUI

struct MainView: View {
    @Bindable var model: AppModel
    @FocusState private var composerFocused: Bool
    @FocusState private var renameFocused: Bool
    @FocusState private var focusedTaskOptionsID: String?
    @FocusState private var searchFocused: Bool
    @State private var questionAnswer = ""
    @State private var composerHovering = false
    @State private var hoveredTaskID: String?
    @State private var searchText = ""
    @State private var followingLatest = true
    @AppStorage("sage.sidebar.collapsed") private var sidebarCollapsed = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        GeometryReader { geometry in
            HStack(spacing: 0) {
                if sidebarCollapsed {
                    collapsedSidebarRail
                        .transition(.move(edge: .leading).combined(with: .opacity))
                } else {
                    sidebar(width: SageLayout.sidebarWidth(for: geometry.size.width))
                        .transition(.move(edge: .leading).combined(with: .opacity))
                    Rectangle()
                        .fill(SageTheme.stroke)
                        .frame(width: 1)
                        .transition(.opacity)
                }
                if model.setup.visible {
                    SetupView(model: model)
                } else if model.settingsVisible {
                    SettingsView(model: model)
                } else {
                    workspace
                }
            }
            .frame(
                width: geometry.size.width / SageLayout.interfaceScale,
                height: geometry.size.height / SageLayout.interfaceScale,
                alignment: .topLeading
            )
            .scaleEffect(SageLayout.interfaceScale, anchor: .topLeading)
            .frame(width: geometry.size.width, height: geometry.size.height, alignment: .topLeading)
        }
        .frame(minWidth: 760, minHeight: 560)
        .background(SageTheme.canvas)
        .background(ConversationWindowProbe { model.setConversationWindow($0) })
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.22), value: sidebarCollapsed)
        .onChange(of: model.composerFocusToken) {
            composerFocused = true
        }
        .onChange(of: model.composerText) { model.prepareIntent(model.composerText) }
        .onChange(of: model.taskFolders) { model.prepareIntent(model.composerText) }
        .onChange(of: model.settingsVisible) { if model.settingsVisible { model.setup.close() } }
        .onChange(of: model.goalBuilderPresented) { if model.goalBuilderPresented { model.setup.close() } }
        .onChange(of: model.fileStreamCopyPresented) { if model.fileStreamCopyPresented { model.setup.close() } }
        .onChange(of: model.pendingDecision?.id) { questionAnswer = "" }
        .onChange(of: model.selectedTaskID) {
            followingLatest = true
        }
        .onChange(of: model.renameFocusToken) {
            renameFocused = true
        }
        .sheet(isPresented: $model.goalBuilderPresented) {
            GoalBuilderView(model: model)
        }
        .sheet(isPresented: $model.fileStreamCopyPresented) {
            FileStreamCopyView(model: model)
        }
        .sheet(isPresented: $model.modelConnectionEditorPresented) {
            ModelConnectionEditor(model: model, connection: model.editingModelConnection,
                                  expectedRevision: model.modelConfiguration?.revision ?? 0)
        }
        .onChange(of: renameFocused) {
            if !renameFocused {
                model.commitRename()
            }
        }
        .alert("Action not completed", isPresented: Binding(
            get: { model.errorMessage != nil },
            set: { if !$0 { model.errorMessage = nil } }
        )) {
            Button("OK", role: .cancel) { model.errorMessage = nil }
        }
        .alert("Delete conversation?", isPresented: Binding(
            get: { model.deleteCandidateID != nil },
            set: { if !$0 { model.cancelDelete() } }
        )) {
            Button("Cancel", role: .cancel) { model.cancelDelete() }
            Button("Delete", role: .destructive) { model.confirmDelete() }
        } message: {
            Text("Remove “\(model.deleteCandidateTitle)” from Recent chats?")
        }
        .sheet(item: $model.pendingDecision) { decision in
            switch decision {
            case .approval(let approval):
                ApprovalView(
                    approval: approval,
                    resolving: model.resolvingDecision,
                    approve: { model.approve(approval) },
                    deny: { model.deny(approval) },
                    stop: { model.cancel(taskID: approval.taskID) },
                    later: { model.deferDecision() }
                )
                .interactiveDismissDisabled()
            case .question(let question):
                questionSheet(question)
            case .learning(let candidate):
                LearningApprovalView(
                    candidate: candidate,
                    busy: model.worldModelBusy,
                    sessionActive: model.learningSessionID != nil,
                    approve: { model.approveLearningCandidate(candidate) },
                    later: { model.deferDecision() }
                )
                .interactiveDismissDisabled()
            case .controllerDraft(let draft):
                ControllerReviewView(
                    draft: draft,
                    busy: model.worldModelBusy,
                    status: model.controllerDraftStatus,
                    review: { model.reviewControllerDraft(draft) },
                    run: { model.runReviewedController(draft) },
                    later: { model.deferDecision() }
                )
                .interactiveDismissDisabled()
            }
        }
    }

    private func sidebar(width: CGFloat) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            sidebarHeader

            Button(action: model.newTask) {
                HStack(spacing: 10) {
                    Image(systemName: "plus")
                        .font(.system(size: 13, weight: .medium))
                        .frame(width: 18, height: 18)
                    Text("New chat")
                        .font(SageTypography.sidebar.weight(.medium))
                    Spacer(minLength: 0)
                    Text("⌘N")
                        .font(.system(size: 10.5))
                        .foregroundStyle(SageTheme.faint)
                }
                .padding(.horizontal, 10)
                .frame(height: SageLayout.sidebarControlHeight)
                .contentShape(Rectangle())
            }
            .buttonStyle(SageSidebarButtonStyle())
            .focusEffectDisabled()
            .padding(.horizontal, SageLayout.sidebarInset)
            .help("New chat (⌘N)")

            HStack(spacing: 10) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 12))
                    .foregroundStyle(SageTheme.muted)
                TextField("Search chats", text: $searchText)
                    .textFieldStyle(.plain)
                    .focused($searchFocused)
                    .accessibilityLabel("Search chats")
                    .help("Search chats (⌘F)")
                if !searchText.isEmpty {
                    Button { searchText = "" } label: { Image(systemName: "xmark.circle.fill") }
                        .buttonStyle(.plain)
                        .foregroundStyle(.secondary)
                        .accessibilityLabel("Clear chat search")
                }
            }
            .font(.system(size: 12))
            .padding(.horizontal, 10)
            .frame(height: 32)
            .background(SageTheme.inputFill.opacity(0.6), in: RoundedRectangle(cornerRadius: SageLayout.sidebarControlRadius, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: SageLayout.sidebarControlRadius, style: .continuous).stroke(searchFocused ? SageTheme.strongStroke : .clear))
            .padding(.horizontal, SageLayout.sidebarInset)
            .padding(.top, 6)
            .padding(.bottom, 16)
            .background {
                Button("Search chats") { searchFocused = true }
                    .keyboardShortcut("f", modifiers: [.command])
                    .hidden().accessibilityHidden(true)
            }

            ScrollView(.vertical) {
                LazyVStack(spacing: 0) {
                    if filteredTasks.isEmpty {
                        Group {
                            if searchText.isEmpty && model.storageLocked {
                                if model.isOpeningProtectedHistory {
                                    HStack(spacing: 8) {
                                        ProgressView().controlSize(.mini)
                                        Text("Loading chats…")
                                    }
                                    .accessibilityElement(children: .combine)
                                } else {
                                    Button(action: model.unlockHistory) {
                                        Label("Load previous chats", systemImage: "clock.arrow.circlepath")
                                    }
                                    .buttonStyle(.plain)
                                    .disabled(model.connectionState != .connected)
                                    .help("Open your saved conversations on this Mac")
                                }
                            } else {
                                Text(searchText.isEmpty ? "No chats yet" : "No matching chats")
                            }
                        }
                            .font(SageTypography.secondary)
                            .foregroundStyle(SageTheme.faint)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.horizontal, SageLayout.sidebarInset)
                            .padding(.vertical, 6)
                    } else {
                        if !pinnedTasks.isEmpty {
                            sidebarSection("Pinned")
                            ForEach(pinnedTasks, id: \.taskID) { task in taskRow(task) }
                        }
                        if !recentTasks.isEmpty {
                            if searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                                ForEach(historySections, id: \.section) { group in
                                    sidebarSection(group.section.rawValue)
                                    ForEach(group.tasks, id: \.taskID) { task in taskRow(task) }
                                }
                            } else {
                                sidebarSection("Results")
                                ForEach(recentTasks, id: \.taskID) { task in taskRow(task) }
                            }
                        }
                    }
                }
                .padding(.horizontal, SageLayout.sidebarInset)
                .padding(.bottom, 6)
            }
            .frame(maxHeight: .infinity)
            .scrollIndicators(.automatic)

            if model.voiceState == .wakeListening {
                HStack(spacing: 8) {
                    Image(systemName: "waveform")
                        .symbolEffect(.variableColor.iterative)
                    Text("Listening for “\(model.wakePhrase)”")
                        .lineLimit(1)
                }
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(.secondary)
                .padding(.horizontal, SageLayout.sidebarInset)
                .padding(.bottom, 8)
            }

            if model.decisionCount > 0 {
                Button(action: model.reviewDecisions) {
                    HStack(spacing: 8) {
                        Image(systemName: "checkmark.shield")
                        Text("Needs your review")
                        Spacer(minLength: 0)
                        Text("\(model.decisionCount)").monospacedDigit()
                    }
                    .font(.system(size: 12, weight: .medium))
                    .padding(10)
                    .background(SageTheme.warning.opacity(0.10), in: RoundedRectangle(cornerRadius: 9))
                }
                .buttonStyle(.plain)
                .foregroundStyle(SageTheme.warning)
                .padding(.horizontal, 12)
                .padding(.bottom, 10)
                .accessibilityLabel("Review \(model.decisionCount) pending requests")
            }

            Button { model.settingsVisible = true } label: {
                HStack(spacing: 10) {
                    Image(systemName: "gearshape").frame(width: 18)
                    Text("Settings")
                    Spacer()
                }
                .font(SageTypography.sidebar)
                .padding(.horizontal, 10)
                .frame(height: 36)
                .contentShape(Rectangle())
            }
            .buttonStyle(SageSidebarButtonStyle(selected: model.settingsVisible))
            .padding(.horizontal, SageLayout.sidebarInset)
            .padding(.bottom, 12)

            Rectangle().fill(SageTheme.stroke).frame(height: 1)
                .padding(.horizontal, SageLayout.sidebarInset).padding(.bottom, 6)
            connectionIndicator
            profileMenu
        }
        .frame(width: width)
        .background(SageTheme.sidebar)
    }

    private var collapsedSidebarRail: some View {
        VStack(spacing: 0) {
            Button {
                withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.22)) { sidebarCollapsed = false }
            } label: {
                Image(systemName: "sidebar.left")
                    .font(.system(size: 12, weight: .medium))
                    .frame(width: 28, height: 28)
                    .contentShape(RoundedRectangle(cornerRadius: SageLayout.smallRadius, style: .continuous))
            }
            .buttonStyle(SageSidebarButtonStyle())
            .padding(.top, 26)
            .help("Show sidebar")
            .accessibilityLabel("Show sidebar")
            Button(action: model.newTask) {
                Image(systemName: "square.and.pencil")
                    .font(.system(size: 14))
                    .frame(width: SageLayout.toolbarButtonSize, height: SageLayout.toolbarButtonSize)
            }
            .buttonStyle(SageSidebarButtonStyle())
            .padding(.top, 14)
            .help("New chat (⌘N)")
            .accessibilityLabel("New chat")
            Spacer(minLength: 0)
            Button { model.settingsVisible = true } label: {
                Image(systemName: "gearshape")
                    .font(.system(size: 14))
                    .frame(width: SageLayout.toolbarButtonSize, height: SageLayout.toolbarButtonSize)
            }
            .buttonStyle(SageSidebarButtonStyle(selected: model.settingsVisible))
            .padding(.bottom, 18)
            .help("Settings")
            .accessibilityLabel("Settings")
        }
        .frame(width: SageLayout.collapsedSidebarWidth)
        .frame(maxHeight: .infinity)
        .background(SageTheme.sidebar)
        .overlay(alignment: .trailing) { Rectangle().fill(SageTheme.stroke).frame(width: 1) }
    }

    private var sidebarHeader: some View {
        HStack(spacing: 8) {
            SageMark(size: 17)
            Text("Sage")
                .font(.system(size: 17, weight: .semibold))
                .tracking(-0.4)
            Spacer(minLength: 4)
            Button {
                withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.22)) { sidebarCollapsed = true }
            } label: {
                Image(systemName: "sidebar.left")
                    .font(.system(size: 12, weight: .regular))
                    .foregroundStyle(SageTheme.muted)
                    .frame(width: 26, height: 26)
                    .contentShape(RoundedRectangle(cornerRadius: SageLayout.smallRadius, style: .continuous))
            }
            .buttonStyle(SageSidebarButtonStyle())
            .focusEffectDisabled()
            .help("Hide sidebar")
            .accessibilityLabel("Hide sidebar")
        }
        .padding(.leading, 24)
        .padding(.trailing, 16)
        .padding(.top, 24)
        .padding(.bottom, 24)
    }

    private var profileName: String {
        NSFullUserName().split(separator: " ").first.map(String.init) ?? NSUserName()
    }

    private var profileMenu: some View {
        HStack(spacing: 0) {
            Button { model.settingsVisible = true } label: {
                HStack(spacing: 11) {
                    Text(String(profileName.prefix(1)).uppercased())
                        .font(.system(size: 11, weight: .medium))
                        .frame(width: 25, height: 25)
                        .background(SageTheme.selectionFill, in: Circle())
                        .overlay(Circle().strokeBorder(SageTheme.stroke))
                    Text(profileName)
                        .font(.system(size: 12, weight: .medium))
                        .lineLimit(1)
                    Spacer(minLength: 0)
                }
                .padding(.leading, 8)
                .frame(height: 40)
                .contentShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            }
            .buttonStyle(SageSidebarButtonStyle())
            .help("Open Settings")
            .accessibilityLabel("\(profileName), open Settings")

            Menu {
                Button("Settings…", systemImage: "gearshape") { model.settingsVisible = true }
                    .keyboardShortcut(",", modifiers: .command)
                Button("Review setup…", systemImage: "checklist") { model.openSetup() }
                Divider()
                Button("New chat", systemImage: "square.and.pencil", action: model.newTask)
            } label: {
                Image(systemName: "ellipsis")
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(.primary)
                    .frame(width: 28, height: 32)
                    .contentShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .padding(.trailing, 2)
            .help("Settings and more")
            .accessibilityLabel("Settings and more")
        }
        .padding(.horizontal, SageLayout.sidebarInset)
        .padding(.bottom, 12)
    }

    private var filteredTasks: [Sage_Ipc_V2_TaskUpdate] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        return model.visibleTasks.filter {
            query.isEmpty || model.displayTitle(for: $0).localizedCaseInsensitiveContains(query)
                || $0.request.localizedCaseInsensitiveContains(query)
        }
    }

    private var pinnedTasks: [Sage_Ipc_V2_TaskUpdate] { filteredTasks.filter { model.isPinned($0.taskID) } }
    private var recentTasks: [Sage_Ipc_V2_TaskUpdate] { filteredTasks.filter { !model.isPinned($0.taskID) } }

    private var historySections: [(section: ChatHistorySection, tasks: [Sage_Ipc_V2_TaskUpdate])] {
        let dates = Dictionary(model.conversations.map { ($0.id, $0.lastActivity) }, uniquingKeysWith: { first, _ in first })
        let now = Date.now
        let calendar = Calendar.current
        let groups = Dictionary(grouping: recentTasks) { task in
            ChatHistorySection.section(for: dates[task.conversationID] ?? nil, now: now, calendar: calendar)
        }
        return ChatHistorySection.allCases.compactMap { section in
            guard let tasks = groups[section], !tasks.isEmpty else { return nil }
            return (section, tasks)
        }
    }

    private func sidebarSection(_ title: String) -> some View {
        Text(title)
            .font(.system(size: 11, weight: .medium))
            .foregroundStyle(SageTheme.muted)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 8)
            .padding(.top, 16)
            .padding(.bottom, 6)
    }

    private var connectionIndicator: some View {
        Group {
            if model.connectionState == .connected {
                EmptyView()
            } else {
                HStack(spacing: 7) {
                    if model.connectionState == .starting {
                        ProgressView().controlSize(.mini)
                    } else {
                        Circle().fill(SageTheme.danger).frame(width: 6, height: 6).accessibilityHidden(true)
                    }
                    Text(model.connectionState == .starting ? "Starting Sage…" : "Sage is offline")
                        .font(SageTypography.secondary)
                        .lineLimit(1)
                    Spacer(minLength: 0)
                    if case .failed = model.connectionState {
                        Button("Reconnect", action: model.reconnect).buttonStyle(.plain)
                            .font(.system(size: 10.5, weight: .semibold))
                    }
                }
                .foregroundStyle(.secondary)
                .padding(.horizontal, SageLayout.sidebarInset)
                .padding(.bottom, 10)
            }
        }
        .accessibilityElement(children: .contain)
    }

    private func taskRow(_ task: Sage_Ipc_V2_TaskUpdate) -> some View {
        let selected = model.selectedTaskID == task.taskID && !model.settingsVisible
        let optionsFocused = focusedTaskOptionsID == task.taskID
        let showingOptions = selected || hoveredTaskID == task.taskID || optionsFocused

        return Group {
            if model.editingTaskID == task.taskID {
                HStack(spacing: 6) {
                    TextField("Chat title", text: $model.editingTaskTitle)
                        .textFieldStyle(.plain)
                        .font(SageTypography.sidebar)
                        .focused($renameFocused)
                        .onSubmit { model.commitRename() }
                        .onExitCommand { model.cancelRename() }
                    Button {
                        model.commitRename()
                    } label: {
                        Image(systemName: "checkmark")
                            .font(.system(size: 11, weight: .bold))
                            .frame(width: 22, height: 22)
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(SageTheme.accent)
                    .help("Save title")
                }
                .padding(.horizontal, 8)
                .frame(height: SageLayout.chatRowHeight)
                .background(SageTheme.selectionFill, in: RoundedRectangle(cornerRadius: 9, style: .continuous))
            } else {
                ZStack(alignment: .trailing) {
                    Button {
                        model.selectTask(task.taskID)
                    } label: {
                        HStack(spacing: 7) {
                            if model.isPinned(task.taskID) {
                                Image(systemName: "pin.fill")
                                    .font(.system(size: 9.5, weight: .semibold))
                                    .foregroundStyle(.secondary)
                                    .accessibilityHidden(true)
                            }
                            Text(model.displayTitle(for: task))
                                .font(SageTypography.sidebar)
                                .lineLimit(1)
                                .truncationMode(.tail)
                            Spacer(minLength: 0)
                            if !isFinished(task.status) || task.status == .interrupted || task.status == .partial {
                                Image(systemName: statusSymbol(task.status))
                                    .font(.system(size: 10))
                                    .foregroundStyle(statusColor(task.status))
                                    .help(TaskPresentation.label(task))
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.leading, 8)
                        .padding(.trailing, 30)
                        .frame(height: SageLayout.chatRowHeight)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(SageSidebarButtonStyle(
                        selected: selected,
                        externallyHovered: showingOptions
                    ))
                    .focusEffectDisabled()
                    .help(model.displayTitle(for: task))
                    .accessibilityLabel(
                        model.isPinned(task.taskID)
                            ? "\(model.displayTitle(for: task)), pinned"
                            : model.displayTitle(for: task)
                    )
                    .accessibilityHint("Open chat")
                    .accessibilityValue(TaskPresentation.label(task))

                    taskOptionsMenu(task, isFocused: optionsFocused, isVisible: showingOptions)
                        .padding(.trailing, 5)
                        .opacity(showingOptions ? 1 : 0)
                }
                .onHover { hovering in
                    if hovering {
                        hoveredTaskID = task.taskID
                    } else if hoveredTaskID == task.taskID {
                        hoveredTaskID = nil
                    }
                }
                .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: showingOptions)
            }
        }
        .frame(maxWidth: .infinity)
        .contextMenu {
            taskMenuItems(task)
        }
    }

    private func taskOptionsMenu(
        _ task: Sage_Ipc_V2_TaskUpdate,
        isFocused: Bool,
        isVisible: Bool
    ) -> some View {
        Menu {
            taskMenuItems(task)
        } label: {
            Image(systemName: "ellipsis")
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(isVisible ? .primary : .secondary)
                .frame(width: 26, height: 26)
                .contentShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
                .background(
                    isFocused ? SageTheme.selectionFill : (isVisible ? SageTheme.hoverFill : Color.clear),
                    in: RoundedRectangle(cornerRadius: 7, style: .continuous)
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .stroke(isFocused ? SageTheme.accent.opacity(0.55) : Color.clear, lineWidth: 1)
                }
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .focused($focusedTaskOptionsID, equals: task.taskID)
        .help("More chat actions")
        .accessibilityLabel("More actions for \(model.displayTitle(for: task))")
        .accessibilityHint("Rename, pin, or delete this chat")
    }

    @ViewBuilder
    private func taskMenuItems(_ task: Sage_Ipc_V2_TaskUpdate) -> some View {
        Button("Rename", systemImage: "pencil") {
            model.beginRename(task)
        }
        Button(
            model.isPinned(task.taskID) ? "Unpin" : "Pin",
            systemImage: model.isPinned(task.taskID) ? "pin.slash" : "pin"
        ) {
            model.togglePinned(task.taskID)
        }
        if task.undoState.isEmpty && task.status == .succeeded && task.totalActions > 0 {
            Divider()
            Button("Save as skill…", systemImage: "bookmark") {
                model.workflow("capture_skill", id: task.taskID, name: model.displayTitle(for: task))
            }
            Button("Save reusable task…", systemImage: "arrow.triangle.branch") {
                model.compileControllerDraft(taskID: task.taskID)
            }
            .disabled(model.worldModelBusy)
            .help("Save an unreviewed draft from this verified task. Review and fresh approval are required before reuse.")
        }
        Divider()
        Button("Delete", systemImage: "trash", role: .destructive) {
            model.requestDelete(task)
        }
    }

    private var workspace: some View {
        VStack(spacing: 0) {
            workspaceToolbar
            if selectedTask != nil || model.selectedConversationID != nil {
                conversation
                composerArea
            } else {
                Spacer(minLength: 24)
                VStack(spacing: 32) {
                    emptyState
                    composerArea
                }
                .padding(.bottom, 72)
                Spacer(minLength: 24)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(SageWorkspaceBackground())
        .onAppear { composerFocused = true }
    }

    private var workspaceToolbar: some View {
        HStack(spacing: 10) {
            if let title = model.selectedConversationTitle {
                Text(title).font(.headline).lineLimit(1)
            }
            Spacer(minLength: 12)
            if model.tasks.contains(where: { !isFinished($0.status) }) || model.stoppingAllTasks || model.airDropTransfer.isBusy || model.companionSharing.hasUnsettledWork {
                Button(action: model.stopAllTasks) {
                    Label(model.stoppingAllTasks ? "Stopping…" : "Stop all", systemImage: "stop.circle")
                }
                .buttonStyle(SageBorderedButtonStyle(destructive: true))
                .help("Stop all Sage tasks")
            }
            if let task = selectedTask { taskToolbarActions(task) }
            Button(action: model.newTask) {
                Image(systemName: "square.and.pencil")
                    .font(.system(size: 15, weight: .regular))
                    .frame(width: SageLayout.toolbarButtonSize, height: SageLayout.toolbarButtonSize)
                    .contentShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
            .buttonStyle(SageSidebarButtonStyle())
            .focusEffectDisabled()
            .help("New chat (⌘N)")
            .accessibilityLabel("New chat")
        }
        .padding(.horizontal, 16)
        .frame(height: 52)
    }

    @ViewBuilder
    private func taskToolbarActions(_ task: Sage_Ipc_V2_TaskUpdate) -> some View {
        if task.undoState.isEmpty && task.continuedTaskID.isEmpty && (task.status == .interrupted || task.status == .paused) {
            Button("Resume") { model.resume(taskID: task.taskID) }.buttonStyle(SageBorderedButtonStyle())
        }
        if task.undoAvailable {
            Button {
                model.undo(taskID: task.taskID)
            } label: {
                Label(task.undoState == "dispatched" || task.undoState == "uncertain" ? "Check Undo" : task.undoState == "prepared" ? "Retry Undo" : "Undo", systemImage: "arrow.uturn.backward")
            }
            .buttonStyle(SageBorderedButtonStyle())
            .help(task.undoSummary.isEmpty ? "Undo the last reversible action" : task.undoSummary)
        }
        if !isFinished(task.status) {
            Button {
                model.cancel(taskID: task.taskID)
            } label: {
                Label("Stop", systemImage: "stop.fill")
            }
            .buttonStyle(SageBorderedButtonStyle(destructive: true))
            .help("Stop task")
        }
    }

    private var conversation: some View {
        Group {
            if selectedTask != nil || model.selectedConversationID != nil {
                ScrollViewReader { proxy in
                  ScrollView(.vertical) {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(model.messages) { message in
                            if let content = TaskPresentation.content(for: message, tasks: model.tasks) {
                                conversationMessage(content: content, role: message.role,
                                                    id: message.taskId ?? message.id, taskID: message.taskId)
                            }
                        }
                        if let task = selectedTask {
                            if !model.messages.contains(where: { $0.taskId == task.taskID && $0.role == "user" }) {
                                requestMessage(task)
                            }
                            if let response = TaskPresentation.response(for: task, messages: model.messages, streamed: model.streamedResponses[task.taskID]) {
                                conversationMessage(content: response, role: "assistant", id: task.taskID, taskID: task.taskID)
                            }
                            if let advice = model.editorGuidance[task.taskID], !isFinished(task.status) {
                                VStack(alignment: .leading, spacing: 5) {
                                    Text("Editor suggestions").font(.subheadline.weight(.semibold))
                                    Text(verbatim: advice).font(.callout).textSelection(.enabled)
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.vertical, 8)
                            }
                            if !isFinished(task.status) { taskProgress(task) }
                        }
                        Color.clear.frame(height: 1).id("conversation-bottom")
                    }
                    .frame(maxWidth: SageLayout.conversationMaxWidth, alignment: .leading)
                    .padding(.horizontal, 20)
                    .padding(.top, 36)
                    .padding(.bottom, 14)
                    .frame(maxWidth: .infinity)
                  }
                  .scrollIndicators(.automatic)
                  .simultaneousGesture(DragGesture(minimumDistance: 3).onChanged { _ in followingLatest = false })
                  .onChange(of: model.streamedResponses[selectedTask?.taskID ?? ""]) {
                      if followingLatest { proxy.scrollTo("conversation-bottom", anchor: .bottom) }
                  }
                  .onChange(of: model.messages.count) {
                      if followingLatest { proxy.scrollTo("conversation-bottom", anchor: .bottom) }
                  }
                  .task(id: model.conversationRenderRevision) {
                      let revision = model.conversationRenderRevision
                      await Task.yield()
                      guard !Task.isCancelled else { return }
                      model.conversationDidRender(revision)
                  }
                  .overlay(alignment: .bottomTrailing) {
                      if !followingLatest {
                          Button {
                              followingLatest = true
                              proxy.scrollTo("conversation-bottom", anchor: .bottom)
                          } label: { Label("Latest", systemImage: "arrow.down") }
                          .buttonStyle(SageBorderedButtonStyle())
                          .padding(16)
                      }
                  }
                }
            } else {
                emptyState
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func requestMessage(_ task: Sage_Ipc_V2_TaskUpdate) -> some View {
        SageConversationMessage(content: task.request, role: "user")
    }

    @ViewBuilder private func conversationMessage(content: String, role: String, id: String, taskID: String?) -> some View {
        let task = model.tasks.first { $0.taskID == taskID }
        SageConversationMessage(
            content: content, role: role, responseID: role == "assistant" ? id : "",
            retry: task == nil ? nil : { if let task { model.retryTask(taskID: task.taskID) } },
            retryEnabled: task.map { isFinished($0.status) } == true
                && model.connectionState == .connected && model.interactionModeReady && !model.isSubmitting
        )
        if role == "assistant", let task, task.fileActivityReport, model.supportsFileActivity {
            SageFileActivityView(model: model, taskID: task.taskID)
        }
        if role == "assistant", let task, task.storedDataReport, model.supportsStoredData {
            SageStoredDataView(model: model, taskID: task.taskID)
        }
        if role == "assistant", let task, !task.suggestedWorkSetup.isEmpty {
            Button("Review work setup") {
                model.composerText = task.suggestedWorkSetup
                model.composerFocusToken = UUID()
            }
            .buttonStyle(SageBorderedButtonStyle())
            .help("Put the setup request in the message box")
            .disabled(!model.composerText.isEmpty || model.isSubmitting)
            .padding(.bottom, 12)
        }
    }

    private func taskProgress(_ task: Sage_Ipc_V2_TaskUpdate) -> some View {
        HStack(spacing: 8) {
            ProgressView().controlSize(.small)
            Text(model.stoppingTaskIDs.contains(task.taskID) ? "Stopping…" : TaskPresentation.label(task))
                .font(SageTypography.secondary)
                .foregroundStyle(.secondary)
        }
        .padding(.vertical, 8)
    }

    private var emptyState: some View {
        VStack(spacing: 22) {
            SageMark(size: 32)
                .foregroundStyle(SageTheme.accent)
            Text("How can I help?")
                .font(SageTypography.welcome)
                .tracking(-0.8)
                .multilineTextAlignment(.center)
        }
        .padding(.horizontal, 24)
        .frame(maxWidth: .infinity)
    }

    private var composerArea: some View {
        VStack(spacing: 8) {
            if let notice = model.refreshNotice {
                HStack {
                    Text(SageErrorPresentation.conversationCopy(for: notice)).font(SageTypography.secondary).foregroundStyle(SageTheme.warning)
                    Spacer(minLength: 8)
                    Button("Reconnect", action: model.reconnect).buttonStyle(.plain)
                }.frame(maxWidth: 920)
            }
            if model.storageLocked && model.isSubmitting {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.mini)
                    Text("Starting your task…")
                }
                .font(.system(size: 12)).foregroundStyle(.secondary)
                .help("Loading saved chats from this Mac.")
                .accessibilityElement(children: .combine)
            }
            if let preview = model.intentPreview, !preview.steps.isEmpty || !preview.routineSuggestions.isEmpty || preview.status == "paused" || preview.status == "stopping" {
                let streamingRead = !preview.streamedPrefix.isEmpty
                    && preview.steps.first?.lowercased().hasPrefix("read ") == true
                VStack(alignment: .leading, spacing: 8) {
                    Label(preview.status == "unavailable" ? "Action unavailable" : preview.status == "paused" ? "Paused" : preview.status == "stopping" ? "Stopping" : preview.status == "suggested" ? "Suggested routine" : streamingRead ? "Reading" : !preview.streamedPrefix.isEmpty ? "Ready for approval" : preview.status == "prepared" ? "Ready to open" : preview.status == "preparing" ? "Preparing" : "Ready",
                          systemImage: preview.status == "paused" ? "pause.circle" : preview.status == "suggested" ? "arrow.triangle.branch" : streamingRead ? "doc.text" : !preview.streamedPrefix.isEmpty ? "waveform" : "bolt.circle")
                        .font(.system(size: 12, weight: .semibold)).foregroundStyle(SageTheme.accent)
                    ForEach(Array(preview.steps.enumerated()), id: \.offset) { index, step in
                        HStack(spacing: 8) {
                            Text("\(index + 1)").monospacedDigit().foregroundStyle(.secondary)
                            Text(step).lineLimit(2)
                        }.font(.system(size: 12))
                    }
                    if !preview.detail.isEmpty {
                        Text(SageErrorPresentation.conversationCopy(for: preview.detail))
                            .font(.system(size: 11)).foregroundStyle(.secondary)
                    }
                    if !preview.routineSuggestions.isEmpty {
                        VStack(alignment: .leading, spacing: 7) {
                            Label("Suggested routines", systemImage: "arrow.triangle.branch")
                                .font(.system(size: 11.5, weight: .semibold))
                                .foregroundStyle(SageTheme.accent)
                            ScrollView(.horizontal) {
                                HStack(spacing: 8) {
                                    ForEach(Array(preview.routineSuggestions.enumerated()), id: \.offset) { _, request in
                                        Button {
                                            model.composerText = request
                                            model.composerFocusToken = UUID()
                                        } label: {
                                            Text(request)
                                                .lineLimit(2)
                                                .fixedSize(horizontal: false, vertical: true)
                                                .frame(maxWidth: 260, alignment: .leading)
                                        }
                                        .buttonStyle(SageBorderedButtonStyle())
                                        .help("Fill the message box with this request")
                                        .accessibilityLabel("Use learned request: \(request)")
                                    }
                                }
                            }
                            .scrollIndicators(.hidden)
                        }
                        .padding(10)
                        .background(SageTheme.stroke.opacity(0.28), in: RoundedRectangle(cornerRadius: 9))
                    }
                }
                .frame(maxWidth: 888, alignment: .leading).padding(14)
                .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 12))
                .accessibilityElement(children: preview.routineSuggestions.isEmpty ? .combine : .contain)
            }
            if model.isSpeaking {
                HStack(spacing: 8) {
                    Label("Speaking", systemImage: "speaker.wave.2.fill")
                        .symbolEffect(.variableColor.iterative)
                        .accessibilityAddTraits(.updatesFrequently)
                    Spacer(minLength: 0)
                    Button {
                        model.stopSpokenReply()
                    } label: {
                        Label("Stop", systemImage: "stop.fill")
                            .font(.system(size: 11.5, weight: .medium))
                    }
                    .buttonStyle(.plain)
                    .help("Stop spoken reply")
                    .accessibilityLabel("Stop spoken reply")
                }
                .font(.system(size: 11.5, weight: .medium))
                .foregroundStyle(.secondary)
                .frame(maxWidth: 920)
                .padding(.bottom, 2)
                .accessibilityElement(children: .contain)
            }
            if let notice = model.voiceNotice {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.circle")
                    Text(SageErrorPresentation.conversationCopy(for: notice))
                        .lineLimit(2)
                    Spacer(minLength: 0)
                    Button("Dismiss") { model.voiceNotice = nil }
                        .buttonStyle(.plain)
                }
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                .frame(maxWidth: 920)
            }

            VStack(alignment: .leading, spacing: 0) {
                if case .listening(let activation) = model.voiceState {
                    HStack(spacing: 9) {
                        Image(systemName: "waveform")
                            .foregroundStyle(SageTheme.accent)
                            .symbolEffect(.variableColor.iterative)
                        Text(model.voiceTranscript.isEmpty
                             ? (activation == .wakeWord ? "Wake word heard — listening…" : "Listening…")
                             : model.voiceTranscript)
                            .font(.system(size: 12.5, weight: .medium))
                            .lineLimit(2)
                        Spacer(minLength: 0)
                        Button("Cancel") { model.cancelVoiceInput() }
                            .font(.system(size: 11.5))
                            .buttonStyle(.plain)
                            .foregroundStyle(.secondary)
                    }
                    .padding(.bottom, 10)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
                }

                if !model.taskFolders.isEmpty {
                    HStack {
                        Text("Can read: " + model.taskFolders.map { URL(fileURLWithPath: $0).lastPathComponent }.joined(separator: ", "))
                            .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        Button("Clear") { model.taskFolders = [] }.buttonStyle(.plain)
                    }.padding(.bottom, 8)
                }
                TextField("Ask Sage anything…", text: $model.composerText, axis: .vertical)
                    .textFieldStyle(.plain)
                    .font(SageTypography.conversation)
                    .focused($composerFocused)
                    .lineLimit(1...5)
                    .padding(.horizontal, 5)
                    .padding(.top, 4)
                    .frame(minHeight: 42, alignment: .topLeading)
                    .accessibilityLabel("Message Sage")
                    .onKeyPress(.return, phases: .down) { press in
                        if press.modifiers.contains(.shift) { return .ignored }
                        if canSubmit { model.submit() }
                        return .handled
                    }

                HStack(alignment: .bottom, spacing: 8) {
                    Button(action: model.chooseTaskFolder) {
                        Image(systemName: "plus")
                            .font(.system(size: 18, weight: .regular))
                            .frame(width: SageLayout.composerButtonSize, height: SageLayout.composerButtonSize)
                            .contentShape(Circle())
                    }
                    .buttonStyle(SageCircleButtonStyle(fill: SageTheme.hoverFill, foreground: .primary))
                    .help("Choose folders this task can read")
                    .accessibilityLabel("Choose folders")
                    .accessibilityHint("Allow this task to read files in selected folders")

                    Spacer(minLength: 0)

                    Button(action: model.toggleVoiceInput) {
                        Image(systemName: microphoneSymbol)
                            .font(.system(size: 15, weight: .regular))
                            .frame(width: SageLayout.composerButtonSize, height: SageLayout.composerButtonSize)
                            .contentShape(Circle())
                    }
                    .buttonStyle(SageCircleButtonStyle(
                        fill: isVoiceActive ? SageTheme.primaryAction : SageTheme.hoverFill,
                        foreground: isVoiceActive ? SageTheme.primaryActionInk : .primary
                    ))
                    .help(isVoiceActive ? "Finish voice input" : "Start voice input")
                    .accessibilityLabel(isVoiceActive ? "Finish voice input" : "Start voice input")

                    if let task = selectedTask, !isFinished(task.status) {
                        Button {
                            model.cancel(taskID: task.taskID)
                        } label: {
                            Image(systemName: "stop.fill")
                                .font(.system(size: 11.5, weight: .bold))
                                .frame(width: SageLayout.composerButtonSize, height: SageLayout.composerButtonSize)
                                .contentShape(Circle())
                        }
                        .buttonStyle(SageCircleButtonStyle(fill: SageTheme.warning, foreground: .white))
                        .help("Stop task")
                        .accessibilityLabel("Stop task")
                    }
                    if (selectedTask.map({ isFinished($0.status) }) ?? true) || !model.composerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        Button {
                            model.submit()
                        } label: {
                            Image(systemName: "arrow.up")
                                .font(.system(size: 16, weight: .medium))
                                .frame(width: SageLayout.composerButtonSize, height: SageLayout.composerButtonSize)
                                .contentShape(Circle())
                        }
                        .buttonStyle(SageCircleButtonStyle(fill: SageTheme.primaryAction, foreground: SageTheme.primaryActionInk))
                        .disabled(!canSubmit)
                        .help(selectedTask.map { !isFinished($0.status) } == true ? "Update request and stop the previous plan" : "Send")
                        .accessibilityLabel(selectedTask.map { !isFinished($0.status) } == true ? "Update request" : "Send")
                        .accessibilityHint("Submit your current request")
                    }
                }

            }
            .padding(12)
            .frame(maxWidth: SageLayout.composerMaxWidth)
            .background(
                (composerFocused || composerHovering)
                    ? SageTheme.inputFocusedFill
                    : SageTheme.inputFill,
                in: RoundedRectangle(cornerRadius: SageLayout.composerRadius, style: .continuous)
            )
            .overlay {
                RoundedRectangle(cornerRadius: SageLayout.composerRadius, style: .continuous)
                    .stroke(
                        composerFocused
                            ? SageTheme.strongStroke.opacity(1.4)
                            : SageTheme.strongStroke.opacity(composerHovering ? 1 : 0.65),
                        lineWidth: 1
                    )
            }
            .shadow(color: Color.black.opacity(0.12), radius: 18, y: 8)
            .onHover { composerHovering = $0 }
        }
        .padding(.horizontal, 36)
        .padding(.top, 6)
        .padding(.bottom, selectedTask == nil ? 0 : 24)
        .frame(maxWidth: .infinity)
    }

    private var selectedTask: Sage_Ipc_V2_TaskUpdate? {
        guard let id = model.selectedTaskID else { return nil }
        return model.tasks.first(where: { $0.taskID == id })
    }

    private var canSubmit: Bool {
        model.connectionState == .connected
            && model.interactionModeReady
            && !model.isSubmitting
            && !model.isOpeningProtectedHistory
            && !model.composerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private var isVoiceActive: Bool {
        if case .listening = model.voiceState { return true }
        return false
    }

    private var microphoneSymbol: String {
        isVoiceActive ? "stop.fill" : "mic"
    }

    private func statusColor(_ status: Sage_Ipc_V2_TaskStatus) -> Color {
        switch status {
        case .succeeded: return SageTheme.success
        case .failed, .interrupted: return SageTheme.danger
        case .cancelled: return .secondary
        case .waitingForApproval, .waitingForUser, .paused, .partial: return SageTheme.warning
        case .planning, .running, .pending: return SageTheme.accent
        default: return .secondary
        }
    }

    private func statusSymbol(_ status: Sage_Ipc_V2_TaskStatus) -> String {
        switch status {
        case .succeeded: return "checkmark.circle.fill"
        case .answered: return "text.bubble"
        case .partial: return "exclamationmark.circle"
        case .failed, .interrupted: return "exclamationmark.triangle.fill"
        case .cancelled: return "minus.circle"
        case .waitingForApproval: return "checkmark.shield"
        case .waitingForUser: return "questionmark.circle"
        case .paused: return "pause.circle"
        case .planning, .running: return "progress.indicator"
        default: return "circle"
        }
    }

    private func isFinished(_ status: Sage_Ipc_V2_TaskStatus) -> Bool {
        [.succeeded, .answered, .partial, .failed, .cancelled, .interrupted].contains(status)
    }

    private func questionSheet(_ question: Sage_Ipc_V2_QuestionRequest) -> some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("More information needed")
                .font(.title2.weight(.semibold))
            Text(question.question)
            TextField("Answer", text: $questionAnswer, axis: .vertical)
                .textFieldStyle(.roundedBorder)
            HStack {
                Button("Stop task", role: .destructive) { model.cancel(taskID: question.taskID) }
                Button("Later", action: model.deferDecision)
                    .disabled(model.resolvingDecision)
                Spacer()
                Button("Send") {
                    model.answer(questionAnswer, question: question)
                }
                .keyboardShortcut(.defaultAction)
                .disabled(model.resolvingDecision || questionAnswer.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(26)
        .frame(width: 480)
        .interactiveDismissDisabled()
    }
}

private struct LearningApprovalView: View {
    let candidate: LearningCandidate
    let busy: Bool
    let sessionActive: Bool
    let approve: () -> Void
    let later: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label("Sage found a control to learn", systemImage: "slider.horizontal.3")
                .font(.system(size: 17, weight: .semibold))
            VStack(alignment: .leading, spacing: 6) {
                Text(candidate.systemLabel)
                    .font(.system(size: 14, weight: .medium))
                Text("\(candidate.label) (\(candidate.role))")
                    .font(.system(size: 13))
            }
            Text("This temporary approval covers this control only, for up to 20 experiments or 10 minutes. Sage will ask you to start each test, change the value by at most one unit, restore its exact previous value and verify the result. No other app action is authorized.")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if sessionActive {
                Text("Stop the current learning session from Sage’s menu bar before approving another control.")
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(SageTheme.warning)
            }
            HStack {
                Button("Review later", action: later)
                    .disabled(busy)
                Spacer()
                Button("Approve temporary session", action: approve)
                    .buttonStyle(SagePrimaryButtonStyle())
                    .disabled(busy || sessionActive)
            }
        }
        .padding(24)
        .frame(width: 500)
    }
}

private struct ApprovalView: View {
    let approval: Sage_Ipc_V2_ApprovalRequest
    let resolving: Bool
    let approve: () -> Void
    let deny: () -> Void
    let stop: () -> Void
    let later: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label(approval.title, systemImage: "exclamationmark.shield")
                .font(.title2.weight(.semibold))
            ViewThatFits(in: .vertical) {
                Text(approval.explanation)
                    .fixedSize(horizontal: false, vertical: true)
                ScrollView {
                    Text(approval.explanation)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            .frame(maxHeight: 260)
            LabeledContent("Resource") {
                Text(approval.resource).textSelection(.enabled)
            }
            LabeledContent("Risk") {
                Text(String(describing: approval.risk).capitalized)
            }
            if approval.requiresNativeAuthentication {
                Label("macOS device authentication is required", systemImage: "touchid")
                    .foregroundStyle(.secondary)
            }
            if !approval.reversible {
                Label("Sage cannot promise this action can be undone", systemImage: "arrow.uturn.backward.slash")
                    .foregroundStyle(.secondary)
            }
            HStack {
                Button("Stop task", role: .destructive, action: stop)
                Button("Later", action: later).disabled(resolving)
                Button("Deny", role: .cancel, action: deny)
                    .disabled(resolving)
                Spacer()
                Button("Approve once", action: approve)
                    .disabled(resolving)
                    .buttonStyle(SagePrimaryButtonStyle())
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(26)
        .frame(width: 520)
    }
}

extension Sage_Ipc_V2_ApprovalRequest: Identifiable {
    var id: String { approvalID }
}

extension Sage_Ipc_V2_QuestionRequest: Identifiable {
    var id: String { questionID }
}
