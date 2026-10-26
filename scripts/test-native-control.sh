#!/bin/sh
set -eu
repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/sage-native-control.XXXXXX")
trap 'rm -rf "$scratch"' EXIT HUP INT TERM
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/ModifierTapRecognizer.swift" \
  "$repository_root/scripts/modifier-tap-smoke.swift" -o "$scratch/modifier-tap"
"$scratch/modifier-tap"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/KnowledgeModels.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SkillInputValues.swift" \
  "$repository_root/apps/macos/Sources/SageMac/VoiceReflex.swift" \
  "$repository_root/scripts/skill-input-smoke.swift" -o "$scratch/skill-input"
"$scratch/skill-input"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/SageClientError.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SageBuildIdentity.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SageErrorPresentation.swift" \
  "$repository_root/apps/macos/Sources/SageMac/ConversationTitle.swift" \
  "$repository_root/scripts/conversation-presentation-smoke.swift" -o "$scratch/conversation-presentation"
"$scratch/conversation-presentation"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/AccessibilityPermissionRequest.swift" \
  "$repository_root/scripts/permission-request-smoke.swift" -o "$scratch/permission-request"
"$scratch/permission-request"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/InstalledApplicationResolver.swift" \
  "$repository_root/scripts/application-resolution-smoke.swift" -o "$scratch/application-resolution"
"$scratch/application-resolution"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/SetupCheckState.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SetupSubmissionOutbox.swift" \
  "$repository_root/scripts/setup-check-smoke.swift" -o "$scratch/setup-check"
"$scratch/setup-check"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/GoalBuilderModels.swift" \
  "$repository_root/scripts/goal-builder-model-smoke.swift" -o "$scratch/goal-builder-model"
"$scratch/goal-builder-model"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/OrderedFrameWriter.swift" \
  "$repository_root/apps/macos/Sources/SageMac/PendingSubmissions.swift" \
  "$repository_root/scripts/ipc-writer-smoke.swift" -o "$scratch/writer"
"$scratch/writer"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/AdapterOperations.swift" \
  "$repository_root/scripts/adapter-cancellation-smoke.swift" -o "$scratch/cancellation"
"$scratch/cancellation"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/PresentationRefreshCoordinator.swift" \
  "$repository_root/scripts/presentation-refresh-smoke.swift" -o "$scratch/presentation"
"$scratch/presentation"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/NativeControlActivation.swift" \
  "$repository_root/apps/macos/Sources/SageMac/NativeTextEntryPreparation.swift" \
  "$repository_root/scripts/native-activation-smoke.swift" -o "$scratch/native-activation"
"$scratch/native-activation"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/NativeTextEntryPreparation.swift" \
  "$repository_root/apps/macos/Sources/SageMac/NativeEditingPreparation.swift" \
  "$repository_root/scripts/native-editing-smoke.swift" -o "$scratch/native-editing"
"$scratch/native-editing" "$repository_root/evals/fixtures/native-editing.json"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/NativeWindowPreparation.swift" \
  "$repository_root/scripts/native-window-smoke.swift" -o "$scratch/native-window"
"$scratch/native-window" "$repository_root/evals/fixtures/native_window_states.json"
swiftc -O -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/AccessibilityPermissionRequest.swift" \
  "$repository_root/apps/macos/Sources/SageMac/AccessibilityDictationTarget.swift" \
  "$repository_root/apps/macos/Sources/SageMac/DictationFieldObservation.swift" \
  "$repository_root/apps/macos/Sources/SageMac/DictationFieldGeometry.swift" \
  "$repository_root/apps/macos/Sources/SageMac/ScreenObservationExclusionPolicy.swift" \
  "$repository_root/scripts/dictation-field-smoke.swift" -o "$scratch/dictation-field"
"$scratch/dictation-field"
swiftc -O -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/VoiceInputController.swift" \
  "$repository_root/apps/macos/Sources/SageMac/LocalWakeWordDetector.swift" \
  "$repository_root/scripts/voice-startup-smoke.swift" -o "$scratch/voice-startup"
"$scratch/voice-startup"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/SageRuntimePaths.swift" \
  "$repository_root/apps/macos/Sources/SageMac/IpcSecretStore.swift" \
  "$repository_root/scripts/runtime-paths-smoke.swift" -o "$scratch/runtime-paths"
"$scratch/runtime-paths"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/ProtectedHistoryAccess.swift" \
  "$repository_root/scripts/protected-history-smoke.swift" -o "$scratch/protected-history"
"$scratch/protected-history"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/SageThemeColors.swift" \
  "$repository_root/scripts/theme-contrast-smoke.swift" -o "$scratch/theme-contrast"
"$scratch/theme-contrast"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/SignedBundleValidationCache.swift" \
  "$repository_root/scripts/signature-cache-smoke.swift" -o "$scratch/signature-cache"
"$scratch/signature-cache"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/MachOSlices.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SignedBundleValidationCache.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SignedApplicationIdentity.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SageClientError.swift" \
  "$repository_root/scripts/signed-process-identity-smoke.swift" -o "$scratch/signed-process-identity"
"$scratch/signed-process-identity"
# New tabs are owned and verified by the Chrome companion. The former native
# Accessibility tab-opening implementation no longer exists.
node --test "$repository_root/integrations/browser/background.test.mjs"
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/NotificationPresentation.swift" \
  "$repository_root/scripts/notification-presentation-smoke.swift" -o "$scratch/notification-presentation"
"$scratch/notification-presentation"
