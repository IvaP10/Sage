import Foundation

@main
struct SkillInputSmoke {
    static func main() throws {
        let parameters = [
            SkillParameterRecord(name: "text", description: "Contents", kind: "text", hasDefault: false, defaultText: ""),
            SkillParameterRecord(name: "count", description: "Count", kind: "integer", hasDefault: true, defaultText: "3"),
            SkillParameterRecord(name: "flag", description: "Flag", kind: "boolean", hasDefault: true, defaultText: "false"),
        ]
        precondition(SkillInputValues.arguments(parameters: parameters, values: [:]) == nil)
        let literal = "Quoted \"value\", café 🧪, ${parameter}, $(never)\nSecond line"
        let supplied = SkillInputValues.arguments(parameters: parameters, values: ["text": literal])!
        precondition(supplied["text"] as? String == literal)
        precondition(supplied["count"] == nil && supplied["flag"] == nil)
        let data = try JSONSerialization.data(withJSONObject: supplied)
        let roundTrip = try JSONSerialization.jsonObject(with: data) as? [String: String]
        precondition(roundTrip?["text"] == literal)
        precondition(SkillInputValues.arguments(parameters: parameters, values: ["text": ""]) == nil)
        precondition(SkillInputValues.arguments(parameters: parameters, values: [:], emptyTextInputs: ["text"])?["text"] as? String == "")
        precondition(SkillInputValues.arguments(parameters: parameters, values: ["text": "OK", "count": "3.5"]) == nil)
        precondition(SkillInputValues.arguments(parameters: parameters, values: ["text": "OK", "flag": "yes"]) == nil)
        precondition(SkillInputValues.arguments(parameters: parameters, values: ["text": "\0"]) == nil)
        precondition(VoiceReflex.requestsGlobalStop("Stop everything you're doing!"))
        precondition(!VoiceReflex.requestsGlobalStop("Stop all notifications"))
        precondition(!VoiceReflex.requestsGlobalStop("Don't stop everything"))
        let candidate = SkillParameterCandidateRecord(
            actionId: UUID().uuidString.lowercased(), pointer: "/content", label: "Recorded contents",
            kind: "text", valueJson: "\"Example\"", valuePreview: "Example", parameter: nil,
            hasDefault: false, defaultJson: "\"Example\""
        )
        let definition = SkillInputValues.definition(candidates: [candidate], selected: [candidate.id], names: [candidate.id: "contents"], defaults: [])!
        let definitionData = try JSONSerialization.data(withJSONObject: definition)
        precondition(!definitionData.isEmpty)
        precondition((definition["parameters"] as? [[String: Any]])?.first?["name"] as? String == "contents")
        precondition(SkillInputValues.definition(candidates: [candidate], selected: [candidate.id], names: [candidate.id: "bad-name"], defaults: []) == nil)
        precondition(SkillInputValues.definition(candidates: [candidate], selected: [candidate.id, "unobserved"], names: [candidate.id: "contents"], defaults: []) == nil)
        print("Skill input encoding, typed defaults, literal text and global Stop routing passed")
    }
}
