import Foundation

enum SkillInputValues {
    static func definition(
        candidates: [SkillParameterCandidateRecord], selected: Set<String>,
        names: [String: String], defaults: Set<String>
    ) -> [String: Any]? {
        var parameters: [String: [String: Any]] = [:]
        var bindings: [[String: Any]] = []
        for candidate in candidates where selected.contains(candidate.id) {
            let name = (names[candidate.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !name.isEmpty, name.utf8.count <= 64,
                  name.first?.isASCII == true, name.first?.isLetter == true,
                  name.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "_") }) else { return nil }
            let value: Any
            if defaults.contains(candidate.id) {
                guard let decoded = try? JSONSerialization.jsonObject(with: Data(candidate.defaultJson.utf8), options: [.fragmentsAllowed]) else { return nil }
                value = decoded
            } else { value = NSNull() }
            let parameter: [String: Any] = ["name": name, "description": candidate.label, "kind": candidate.kind, "default": value]
            if let previous = parameters[name] {
                guard previous["kind"] as? String == candidate.kind,
                      let first = try? JSONSerialization.data(withJSONObject: ["value": previous["default"]!], options: [.sortedKeys]),
                      let second = try? JSONSerialization.data(withJSONObject: ["value": value], options: [.sortedKeys]),
                      first == second else { return nil }
            } else { parameters[name] = parameter }
            bindings.append(["action_id": candidate.actionId, "pointer": candidate.pointer, "parameter": name])
        }
        guard parameters.count <= 16, bindings.count <= 128, bindings.count == selected.count else { return nil }
        return ["parameters": parameters.keys.sorted().compactMap { parameters[$0] }, "bindings": bindings]
    }

    static func arguments(parameters: [SkillParameterRecord], values: [String: String], emptyTextInputs: Set<String> = []) -> [String: Any]? {
        var result: [String: Any] = [:]
        for parameter in parameters {
            if parameter.kind == "text", emptyTextInputs.contains(parameter.name) {
                result[parameter.name] = ""
                continue
            }
            if values[parameter.name] == nil {
                if parameter.hasDefault { continue }
                return nil
            }
            let text = values[parameter.name] ?? parameter.defaultText
            switch parameter.kind {
            case "text":
                guard (!text.isEmpty || (parameter.hasDefault && parameter.defaultText.isEmpty)),
                      text.utf8.count <= 4096, !text.contains("\0") else { return nil }
                result[parameter.name] = text
            case "boolean":
                guard text == "true" || text == "false" else { return nil }
                result[parameter.name] = text == "true"
            case "integer":
                if let value = Int64(text) { result[parameter.name] = value }
                else if let value = UInt64(text) { result[parameter.name] = value }
                else { return nil }
            case "number":
                guard let value = Double(text), value.isFinite else { return nil }
                result[parameter.name] = value
            default: return nil
            }
        }
        return result
    }
}

