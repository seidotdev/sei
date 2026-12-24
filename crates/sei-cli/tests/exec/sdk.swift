// An application in Swift: pair, ask, be refused, and follow. Prints the events it saw as JSON.
import Foundation

@main
struct App {
    static func main() async throws {
        let (dir, link, session) = (CommandLine.arguments[1], CommandLine.arguments[2], CommandLine.arguments[3])
        try await pair(dir: dir, link: link, name: "work", label: "app", kind: .ios)
        guard try paired(dir: dir) == ["work"] else { fatalError("it was not remembered") }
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
