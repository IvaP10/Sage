import ApplicationServices
import CryptoKit
import Darwin
import Foundation

/// The subset of a signed application's scripting dictionary needed to add
/// one local image to an already open document. The system suite is the only
/// external include recognized. No AppleScript source is loaded or evaluated.
struct DocumentImageDictionary: Equatable, Sendable {
    enum DocumentIDKind: String, Sendable { case text, integer }

    let windowClass: UInt32
    let windowID: UInt32
    let windowDocument: UInt32
    let windowMinimized: UInt32
    let documentClass: UInt32
    let documentID: UInt32
    let documentIDKind: DocumentIDKind
    let documentName: UInt32
    let documentFile: UInt32
    let documentProtected: UInt32?
    let imageClass: UInt32
    let imageFile: UInt32
    let digest: String

    static func load(from bundle: URL) throws -> Self {
        let bundle = bundle.standardizedFileURL.resolvingSymlinksInPath()
        guard let declaration = Bundle(url: bundle)?.object(forInfoDictionaryKey: "OSAScriptingDefinition") as? String,
              (1...128).contains(declaration.utf8.count),
              declaration.unicodeScalars.allSatisfy({ CharacterSet.alphanumerics.contains($0) || " ._-".unicodeScalars.contains($0) }),
              declaration.first != "." else { throw DocumentImageError.unsupported }
        let filename = declaration.hasSuffix(".sdef") ? declaration : declaration + ".sdef"
        let resource = bundle.appendingPathComponent("Contents/Resources/" + filename)
        return try parse(read(resource))
    }

    static func parse(_ data: Data) throws -> Self {
        let root = try dictionary(data)
        var suites = root.elements(forName: "suite")
        var hasher = SHA256()
        hasher.update(data: data)
        let includes = (root.children ?? []).compactMap { $0 as? XMLElement }.filter { $0.localName == "include" }
        let standard = URL(fileURLWithPath: "/System/Library/ScriptingDefinitions/CocoaStandard.sdef")
        if !includes.isEmpty {
            guard let include = includes.only, include.uri == "http://www.w3.org/2001/XInclude",
                  include.attribute(forName: "href")?.stringValue == standard.absoluteString,
                  include.attribute(forName: "xpointer")?.stringValue == "xpointer(/dictionary/suite)",
                  (include.children ?? []).isEmpty else { throw DocumentImageError.unsupported }
            let standardData = try read(standard)
            suites += try dictionary(standardData).elements(forName: "suite")
            hasher.update(data: standardData)
        }
        let classes = suites.flatMap { $0.elements(forName: "class") }
        let extensions = suites.flatMap { $0.elements(forName: "class-extension") }
        func declarations(_ name: String) throws -> (UInt32, [XMLElement]) {
            guard let base = classes.filter({ $0.term == name }).only,
                  let code = base.code else { throw DocumentImageError.unsupported }
            return (code, [base] + extensions.filter { $0.attribute(forName: "extends")?.stringValue == name })
        }
        func command(_ name: String, code: String, shape: (XMLElement) -> Bool) -> Bool {
            let declared = suites.flatMap { $0.elements(forName: "command") }.filter { $0.term == name }
            return !declared.isEmpty && declared.allSatisfy { $0.attribute(forName: "code")?.stringValue == code && shape($0) }
        }
        let (_, app) = try declarations("application")
        let (windowClass, window) = try declarations("window")
        let (documentClass, document) = try declarations("document")
        let (imageClass, image) = try declarations("image")
        let identity = try property("id", of: document)
        guard let identityKind = DocumentIDKind(rawValue: identity.type),
              app.containsElement("window"), app.containsElement("document"), document.containsElement("image"),
              Set([windowClass, documentClass, imageClass]).count == 3,
              command("count", code: "corecnte", shape: { item in
                  item.hasTypedChild("direct-parameter", type: "specifier")
                      && item.hasParameter("each", code: "kocl", type: "type")
                      && item.hasTypedChild("result", type: "integer")
              }),
              command("make", code: "corecrel", shape: { item in
                  item.hasParameter("new", code: "kocl", type: "type")
                      && item.hasParameter("at", code: "insh", type: "location specifier")
                      && item.hasParameter("with properties", code: "prdt", type: "record")
                      && item.hasTypedChild("result", type: "specifier")
              }) else { throw DocumentImageError.unsupported }
        let protected = document.flatMap { $0.elements(forName: "property") }.contains { $0.term == "password protected" }
        return try Self(
            windowClass: windowClass,
            windowID: property("id", of: window, type: "integer").code,
            windowDocument: property("document", of: window, type: "document").code,
            windowMinimized: property("miniaturized", of: window, type: "boolean").code,
            documentClass: documentClass,
            documentID: identity.code,
            documentIDKind: identityKind,
            documentName: property("name", of: document, type: "text").code,
            documentFile: property("file", of: document, type: "file").code,
            documentProtected: protected ? property("password protected", of: document, type: "boolean").code : nil,
            imageClass: imageClass,
            imageFile: property("file", of: image, type: "file").code,
            digest: lowercaseHex(hasher.finalize())
        )
    }

    private static func property(_ name: String, of declarations: [XMLElement], type expected: String? = nil) throws -> (type: String, code: UInt32) {
        let properties = declarations.flatMap { $0.elements(forName: "property") }
        guard let property = properties.filter({ $0.term == name }).only,
              let code = property.code, let type = property.attribute(forName: "type")?.stringValue,
              expected.map({ $0 == type }) != false,
              property.attribute(forName: "access")?.stringValue != "w",
              properties.filter({ $0.code == code }).count == 1 else { throw DocumentImageError.unsupported }
        return (type, code)
    }

    private static func dictionary(_ data: Data) throws -> XMLElement {
        guard (1...maximumBytes).contains(data.count), let text = String(data: data, encoding: .utf8),
              let start = text.range(of: "<dictionary")?.lowerBound else { throw DocumentImageError.unsupported }
        // Parse only the dictionary element. DTDs and XML entities cannot
        // introduce declarations or cause a file or network lookup.
        let body = text[start...]
        guard !body.contains("<!DOCTYPE"), !body.contains("<!ENTITY"),
              let root = try XMLDocument(data: Data(body.utf8), options: [.nodeLoadExternalEntitiesNever]).rootElement(),
              root.name == "dictionary" else { throw DocumentImageError.unsupported }
        return root
    }

    private static let maximumBytes = 512 * 1024

    private static func read(_ url: URL) throws -> Data {
        guard url.standardizedFileURL == url.resolvingSymlinksInPath() else { throw DocumentImageError.unsupported }
        let descriptor = open(url.path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
        guard descriptor >= 0 else { throw DocumentImageError.unsupported }
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        var stamp = stat()
        guard fstat(descriptor, &stamp) == 0, stamp.st_mode & S_IFMT == S_IFREG,
              (1...maximumBytes).contains(Int(stamp.st_size)),
              let data = try handle.read(upToCount: maximumBytes + 1), data.count == Int(stamp.st_size) else {
            throw DocumentImageError.unsupported
        }
        return data
    }
}

enum DocumentImageError: LocalizedError {
    case unsupported, changed, unavailable, permission, protected, unverified

    var errorDescription: String? {
        switch self {
        case .unsupported: "This app does not declare the document and image operations Sage needs."
        case .changed: "The reviewed editor, window, document or image changed."
        case .unavailable: "Open the intended document in the requested app."
        case .permission: "Allow Sage to control the requested app in macOS Automation settings."
        case .protected: "Sage cannot insert an image into a password-protected document."
        case .unverified: "Sage could not verify that the image was added to the reviewed document."
        }
    }
}

/// The returned identifier is used as an object specifier, not as AppleScript
/// or a filename. Across an approval, the window and document must both match.
struct DocumentImageContext: Equatable, Sendable {
    enum Identifier: Equatable, Sendable {
        case text(String)
        case integer(Int32)

        var descriptor: NSAppleEventDescriptor {
            switch self {
            case .text(let value): NSAppleEventDescriptor(string: value)
            case .integer(let value): NSAppleEventDescriptor(int32: value)
            }
        }

        var digest: String {
            let value = switch self {
            case .text(let value): "text\n\(value)"
            case .integer(let value): "integer\n\(value)"
            }
            return lowercaseHex(SHA256.hash(data: Data(value.utf8)))
        }
    }

    let windowID: Int32
    let documentID: Identifier
    let documentName: String
    let documentURL: URL?
    let imageCount: Int32
}

/// Sends only the three fixed Core-suite Apple events needed by this task.
/// A process address and unique document identifier avoid front-app activation
/// or an insertion that follows a changed front window.
struct DocumentImageAutomation {
    let processID: pid_t
    let dictionary: DocumentImageDictionary
    private let deliver: (NSAppleEventDescriptor, TimeInterval) throws -> NSAppleEventDescriptor

    init(processID: pid_t, dictionary: DocumentImageDictionary,
         deliver: @escaping (NSAppleEventDescriptor, TimeInterval) throws -> NSAppleEventDescriptor = {
             try $0.sendEvent(options: [.waitForReply, .neverInteract], timeout: $1)
         }) {
        self.processID = processID
        self.dictionary = dictionary
        self.deliver = deliver
    }

    func checkPermission(allowPrompt: Bool) throws {
        guard processID > 0 else { throw DocumentImageError.changed }
        let address = NSAppleEventDescriptor(processIdentifier: processID)
        guard let target = address.aeDesc else { throw DocumentImageError.unavailable }
        let status = AEDeterminePermissionToAutomateTarget(target, AEEventClass(kAECoreSuite), AEEventID(kAEGetData), allowPrompt)
        guard status == noErr else { throw DocumentImageError.permission }
    }

    func capture(deadline: Date) throws -> DocumentImageContext {
        let window = try object(dictionary.windowClass, form: UInt32(formAbsolutePosition),
                                data: NSAppleEventDescriptor(int32: 1))
        let windowID = try integer(get(dictionary.windowID, of: window, deadline: deadline))
        guard windowID > 0 else { throw DocumentImageError.unavailable }
        let boundWindow = try object(dictionary.windowClass, form: UInt32(formUniqueID),
                                     data: NSAppleEventDescriptor(int32: windowID))
        guard try !boolean(get(dictionary.windowMinimized, of: boundWindow, deadline: deadline)) else {
            throw DocumentImageError.unavailable
        }
        let frontDocument = try property(dictionary.windowDocument, of: boundWindow)
        let id = try identifier(get(dictionary.documentID, of: frontDocument, deadline: deadline))
        let boundDocument = try document(id)
        let name = try string(get(dictionary.documentName, of: boundDocument, deadline: deadline), limit: 256)
        let url = try optionalFile(get(dictionary.documentFile, of: boundDocument, deadline: deadline))
        if let flag = dictionary.documentProtected, try boolean(get(flag, of: boundDocument, deadline: deadline)) {
            throw DocumentImageError.protected
        }
        let count = try imageCount(in: boundDocument, deadline: deadline)
        guard try integer(get(dictionary.windowID, of: window, deadline: deadline)) == windowID,
              try identifier(get(dictionary.documentID, of: frontDocument, deadline: deadline)) == id else {
            throw DocumentImageError.changed
        }
        return DocumentImageContext(windowID: windowID, documentID: id, documentName: name,
                                    documentURL: url, imageCount: count)
    }

    func makeImage(in context: DocumentImageContext, source: URL, deadline: Date) throws {
        guard Self.isLocalFile(source) else { throw DocumentImageError.changed }
        let record = NSAppleEventDescriptor.record()
        record.setDescriptor(NSAppleEventDescriptor(fileURL: source), forKeyword: dictionary.imageFile)
        let insertion = NSAppleEventDescriptor.record()
        insertion.setDescriptor(try document(context.documentID), forKeyword: UInt32(keyAEObject))
        insertion.setDescriptor(NSAppleEventDescriptor(enumCode: UInt32(kAEEnd)), forKeyword: UInt32(keyAEPosition))
        guard let location = insertion.coerce(toDescriptorType: UInt32(typeInsertionLoc)) else {
            throw DocumentImageError.unavailable
        }
        let event = coreEvent(UInt32(kAECreateElement))
        event.setParam(NSAppleEventDescriptor(typeCode: dictionary.imageClass), forKeyword: UInt32(keyAEObjectClass))
        event.setParam(location, forKeyword: UInt32(keyAEInsertHere))
        event.setParam(record, forKeyword: UInt32(keyAEPropData))
        _ = try send(event, deadline: deadline, limit: 10)
    }

    /// A separate read addresses the original document by identifier and
    /// checks the exact staged file among the image sources reported after
    /// the import. A command reply or a changed object count alone is weak.
    func verifyImage(in context: DocumentImageContext, source: URL, deadline: Date) throws -> Int32 {
        let target = try document(context.documentID)
        guard try identifier(get(dictionary.documentID, of: target, deadline: deadline)) == context.documentID,
              try optionalFile(get(dictionary.documentFile, of: target, deadline: deadline)) == context.documentURL else {
            throw DocumentImageError.changed
        }
        let count = try imageCount(in: target, deadline: deadline)
        guard count == context.imageCount + 1 else { throw DocumentImageError.unverified }
        let images = try object(dictionary.imageClass, form: UInt32(formAbsolutePosition),
                                data: NSAppleEventDescriptor(enumCode: UInt32(kAEAll)), in: target)
        let files = try get(dictionary.imageFile, of: images, deadline: deadline)
        guard files.descriptorType == UInt32(typeAEList), files.numberOfItems == count else {
            throw DocumentImageError.unverified
        }
        let matches = (1...Int(count)).filter { index in
            guard let entry = files.atIndex(index), let url = try? optionalFile(entry) else { return false }
            return url.standardizedFileURL == source.standardizedFileURL
        }
        guard matches.count == 1, try imageCount(in: target, deadline: deadline) == count else {
            throw DocumentImageError.unverified
        }
        return count
    }

    private func coreEvent(_ eventID: UInt32) -> NSAppleEventDescriptor {
        NSAppleEventDescriptor(eventClass: UInt32(kAECoreSuite), eventID: eventID,
                               targetDescriptor: NSAppleEventDescriptor(processIdentifier: processID),
                               returnID: Int16(kAutoGenerateReturnID), transactionID: Int32(kAnyTransactionID))
    }

    private func send(_ event: NSAppleEventDescriptor, deadline: Date, limit: TimeInterval = 1) throws -> NSAppleEventDescriptor {
        try Task.checkCancellation()
        let remaining = min(limit, deadline.timeIntervalSinceNow)
        guard remaining > 0, processID > 0 else { throw DocumentImageError.changed }
        let reply = try deliver(event, remaining)
        if let error = reply.paramDescriptor(forKeyword: UInt32(keyErrorNumber)), error.int32Value != 0 {
            if error.int32Value == -1743 { throw DocumentImageError.permission }
            throw DocumentImageError.unavailable
        }
        try Task.checkCancellation()
        guard Date() < deadline else { throw DocumentImageError.changed }
        return reply
    }

    private func get(_ code: UInt32, of subject: NSAppleEventDescriptor, deadline: Date) throws -> NSAppleEventDescriptor {
        let event = coreEvent(UInt32(kAEGetData))
        event.setParam(try property(code, of: subject), forKeyword: UInt32(keyDirectObject))
        guard let value = try send(event, deadline: deadline).paramDescriptor(forKeyword: UInt32(keyDirectObject)) else {
            throw DocumentImageError.unavailable
        }
        return value
    }

    private func imageCount(in target: NSAppleEventDescriptor, deadline: Date) throws -> Int32 {
        let event = coreEvent(UInt32(kAECountElements))
        event.setParam(target, forKeyword: UInt32(keyDirectObject))
        event.setParam(NSAppleEventDescriptor(typeCode: dictionary.imageClass), forKeyword: UInt32(keyAEObjectClass))
        guard let value = try send(event, deadline: deadline).paramDescriptor(forKeyword: UInt32(keyDirectObject)),
              (0...512).contains(try integer(value)) else { throw DocumentImageError.unavailable }
        return value.int32Value
    }

    private func document(_ id: DocumentImageContext.Identifier) throws -> NSAppleEventDescriptor {
        try object(dictionary.documentClass, form: UInt32(formUniqueID), data: id.descriptor)
    }

    private func property(_ code: UInt32, of subject: NSAppleEventDescriptor) throws -> NSAppleEventDescriptor {
        try object(UInt32(cProperty), form: UInt32(formPropertyID), data: NSAppleEventDescriptor(typeCode: code), in: subject)
    }

    private func object(_ type: UInt32, form: UInt32, data: NSAppleEventDescriptor,
                        in container: NSAppleEventDescriptor = .null()) throws -> NSAppleEventDescriptor {
        let record = NSAppleEventDescriptor.record()
        record.setDescriptor(NSAppleEventDescriptor(typeCode: type), forKeyword: UInt32(keyAEDesiredClass))
        record.setDescriptor(NSAppleEventDescriptor(enumCode: form), forKeyword: UInt32(keyAEKeyForm))
        record.setDescriptor(data, forKeyword: UInt32(keyAEKeyData))
        record.setDescriptor(container, forKeyword: UInt32(keyAEContainer))
        guard let specifier = record.coerce(toDescriptorType: UInt32(typeObjectSpecifier)) else {
            throw DocumentImageError.unavailable
        }
        return specifier
    }

    private func identifier(_ value: NSAppleEventDescriptor) throws -> DocumentImageContext.Identifier {
        switch dictionary.documentIDKind {
        case .text: .text(try string(value, limit: 256))
        case .integer: .integer(try integer(value))
        }
    }

    private func integer(_ value: NSAppleEventDescriptor) throws -> Int32 {
        guard value.descriptorType == UInt32(typeSInt32) else { throw DocumentImageError.unavailable }
        return value.int32Value
    }

    private func boolean(_ value: NSAppleEventDescriptor) throws -> Bool {
        guard [UInt32(typeBoolean), UInt32(typeTrue), UInt32(typeFalse)].contains(value.descriptorType) else {
            throw DocumentImageError.unavailable
        }
        return value.booleanValue
    }

    private func string(_ value: NSAppleEventDescriptor, limit: Int) throws -> String {
        guard [UInt32(typeUnicodeText), UInt32(typeUTF8Text), UInt32(typeChar)].contains(value.descriptorType),
              let text = value.stringValue, (1...limit).contains(text.utf8.count),
              !text.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw DocumentImageError.unavailable
        }
        return text
    }

    private func optionalFile(_ value: NSAppleEventDescriptor) throws -> URL? {
        let missingValueCode: UInt32 = 0x6d73_6e67 // 'msng' in ASRegistry.h
        if value.descriptorType == UInt32(typeNull) ||
            (value.descriptorType == UInt32(typeType) && value.typeCodeValue == missingValueCode) { return nil }
        guard value.descriptorType == UInt32(typeFileURL), let url = value.fileURLValue,
              Self.isLocalFile(url) else { throw DocumentImageError.unavailable }
        return url.standardizedFileURL
    }

    private static func isLocalFile(_ url: URL) -> Bool {
        url.isFileURL && (url.host == nil || url.host == "" || url.host == "localhost")
            && url.path.hasPrefix("/") && url.path.utf8.count <= 4_096 && url.query == nil && url.fragment == nil
            && !url.path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
    }
}

private extension Array {
    var only: Element? { count == 1 ? first : nil }
}

private extension XMLElement {
    var term: String? { attribute(forName: "name")?.stringValue }
    var code: UInt32? {
        guard let value = attribute(forName: "code")?.stringValue, value.utf8.count == 4,
              value.utf8.allSatisfy({ (32...126).contains($0) }) else { return nil }
        return value.utf8.reduce(0) { ($0 << 8) | UInt32($1) }
    }
    func hasTypedChild(_ name: String, type: String) -> Bool {
        elements(forName: name).only?.attribute(forName: "type")?.stringValue == type
    }
    func hasParameter(_ name: String, code: String, type: String) -> Bool {
        guard let parameter = elements(forName: "parameter").filter({ $0.term == name }).only else { return false }
        return parameter.attribute(forName: "code")?.stringValue == code && parameter.attribute(forName: "type")?.stringValue == type
    }
}

private extension Array where Element == XMLElement {
    func containsElement(_ type: String) -> Bool {
        flatMap { $0.elements(forName: "element") }.filter { $0.attribute(forName: "type")?.stringValue == type }.count == 1
    }
}

private func lowercaseHex<D: Sequence>(_ bytes: D) -> String where D.Element == UInt8 {
    bytes.map { String(format: "%02x", $0) }.joined()
}
