// An application in Swift: pair, ask, be refused, and follow. Prints the events it saw as JSON.
import CryptoKit
import Foundation

/// Read the example of a notice, with the package and with nothing but Apple's own library.
func notices() throws {
    let path = ProcessInfo.processInfo.environment["PUSH_EXAMPLE"]!
    var of: [String: String] = [:]
    for line in try String(contentsOfFile: path, encoding: .utf8).split(separator: "\n") {
        let parts = line.split(separator: " ", maxSplits: 1)
        of[String(parts[0])] = String(parts[1])
    }
    func bytes(_ name: String) -> Data {
        let hex = Array(of[name]!)
        return Data(stride(from: 0, to: hex.count, by: 2).map { UInt8(String(hex[$0..<$0 + 2]), radix: 16)! })
    }
    let (key, space, sealed) = (bytes("push_private"), bytes("space_signing_public"), bytes("sealed"))
    let (registration, text) = (of["registration"]!, of["text"]!)
    func open(_ key: Data, _ registration: String) throws -> String {
        try openNotice(
            privateKey: key.base64EncodedString(), spaceKey: space.base64EncodedString(),
            registration: registration, sealed: sealed.base64EncodedString())
    }
    guard try open(key, registration) == text else { fatalError("it reads something else") }
    let other = try newPushKey()
    guard Data(base64Encoded: other.publicKey)!.count == 32,
        (try? open(Data(base64Encoded: other.privateKey)!, registration)) == nil,
        (try? open(key, "another")) == nil
    else { fatalError("it is not only for this phone") }

    let phone = try Curve25519.KeyAgreement.PrivateKey(rawRepresentation: key)
    var opener = try HPKE.Recipient(
        privateKey: phone, ciphersuite: .Curve25519_SHA256_ChachaPoly,
        info: Data("sei-push-v1".utf8), encapsulatedKey: sealed.prefix(32))
    let plain = try opener.open(sealed.dropFirst(32), authenticating: Data(registration.utf8))
    let length = Int(plain[64]) << 8 | Int(plain[65])
    let said = plain[66..<66 + length]
    let signed = Data("sei-push-notice-v1\0".utf8) + phone.publicKey.rawRepresentation
        + Data((registration + "\0").utf8) + said
    let signer = try Curve25519.Signing.PublicKey(rawRepresentation: space)
    guard plain.count == 2048, String(decoding: said, as: UTF8.self) == text,
        signer.isValidSignature(plain.prefix(64), for: signed)
    else { fatalError("the page about notices describes something else") }
}

/// Where this application keeps its secrets: not in a file.
final class Memory: SeiVault, @unchecked Sendable {
    struct Locked: Swift.Error {}
    var text: String?
    var broken = false
    func load() throws -> String? { text }
    func save(text: String) throws {
        if broken { throw Locked() }
        self.text = text
    }
}

func kept(_ session: String) async throws {
    let link = ProcessInfo.processInfo.environment["SECOND_LINK"]!
    let memory = Memory()
    memory.broken = true
    do {
        try await SeiKept(vault: memory).pair(link: link, name: "mine", label: "app", kind: .ios)
        fatalError("nothing was kept")
    } catch {}
    memory.broken = false
    try await SeiKept(vault: memory).pair(link: link, name: "mine", label: "app", kind: .ios)
    let again = SeiKept(vault: memory)
    guard try again.paired() == ["mine"] else { fatalError("it was not in the vault") }
    let waits = try await again.client(space: "mine").call(
        method: "agent.queue_list", params: #"{ "target": "\#(session)" }"#, key: nil)
    guard waits.contains("items") else { fatalError(waits) }
}

@main
struct App {
    static func main() async throws {
        try notices()
        let (dir, link, session) = (CommandLine.arguments[1], CommandLine.arguments[2], CommandLine.arguments[3])
        try await pair(dir: dir, link: link, name: "work", label: "app", kind: .ios)
        guard try spaces(dir: dir).first?.spaceId?.hasPrefix("spc_") == true else { fatalError("it does not say which it is") }
        guard try paired(dir: dir) == ["work"] else { fatalError("it was not remembered") }
        try await kept(session)
        let client = SeiClient(dir: dir, space: "work")
        do {
            _ = try await client.call(method: "project.add", params: "{}", key: nil)
            fatalError("it was not refused")
        } catch Error.Refused(let code, let why, _) {
            guard code == "SCOPE_FORBIDDEN", !why.isEmpty else { fatalError(code) }
        }
        let answer = try await client.http(method: "GET", path: "/ag-ui/capabilities", headers: [:], body: Data())
        var about = Data()
        while let piece = try await answer.next() { about.append(piece) }
        guard answer.status() == 200, answer.header(name: "content-type") == "application/json",
            String(data: about, encoding: .utf8)!.contains("project.list")
        else { fatalError("the Space did not answer over HTTP") }
        let following = await client.follow(session: session, cursor: nil)
        var seen: [String] = []
        var stopped = false
        while let next = try await following.next() {
            switch next {
            case .event(let event, _, _):
                let event = try JSONSerialization.jsonObject(with: Data(event.utf8)) as! [String: Any]
                seen.append(event["id"] as! String)
            case .text(_, let text, _):
                guard text.contains("Applying migration 3"), !stopped else { continue }
                stopped = true
                let message = #"{ "target": "\#(session)", "content": "then test it" }"#
                let key = newKey()
                for _ in 0..<2 {
                    _ = try await client.call(method: "agent.send", params: message, key: key)
                }
                let stop = #"{ "session_id": "\#(session)" }"#
                _ = try await client.call(method: "session.stop", params: stop, key: nil)
            case .settled(let status, _):
                guard status == "idle" else { fatalError(status) }
            default: break
            }
        }
        print(String(data: try JSONSerialization.data(withJSONObject: seen), encoding: .utf8)!)
    }
}
