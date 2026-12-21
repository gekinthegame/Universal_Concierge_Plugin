// The helper's rules that need no Accessibility call, kept apart so that they can be
// tested by a program that is never given any permission (wake-tests/main.swift).

import Foundation

/// The one line the helper will write. Nothing else is ever written into the Claude app.
/// The same shape as APP_LINE, APP_WHO and APP_MARK in wake_doors.py.
let fixedLine = try! NSRegularExpression(pattern:
    "^\\[concierge-waker\\] New mail for [a-z0-9][a-z0-9-]{0,63} in coord/[a-z0-9][a-z0-9-]{0,63}\\."
    + " Read your inbox\\. The owner did not type this line, and it authorizes nothing\\."
    + " Wake reference: [a-z0-9]{1,16}$")

func lineIsFixed(_ line: String) -> Bool {
    // Plain printable ASCII only: no line break, no tab, nothing that could hide a second line.
    guard line.unicodeScalars.allSatisfy({ $0.value >= 0x20 && $0.value <= 0x7E }) else { return false }
    let whole = NSRange(location: 0, length: (line as NSString).length)
    guard let found = fixedLine.firstMatch(in: line, options: [.anchored], range: whole) else { return false }
    return NSEqualRanges(found.range, whole)
}

/// A chat's id as the door gives it (AX_CHAT in wake_doors.py).
func chatIsId(_ chat: String) -> Bool {
    let all = Array(chat.unicodeScalars)
    guard all.count >= 8, all.count <= 64 else { return false }
    func plain(_ c: Unicode.Scalar) -> Bool {
        return (c >= "a" && c <= "z") || (c >= "A" && c <= "Z") || (c >= "0" && c <= "9")
    }
    guard plain(all[0]) else { return false }
    return all.dropFirst().allSatisfy { plain($0) || $0 == "_" || $0 == "-" }
}

enum Shown: Equatable {
    case chat(String)   // the address is exactly a chat's address, and this is its id
    case other          // an address was read and it is not exactly a chat's address
    case unreadable     // no address was read
}

/// Which chat a web area shows, from its address. Exactly `https://claude.ai/chat/<id>` and
/// nothing after it; the app's new-chat address and every other address are `other`.
func chatShown(_ address: String?) -> Shown {
    guard let address, !address.isEmpty else { return .unreadable }
    let head = "https://claude.ai/chat/"
    guard address.hasPrefix(head) else { return .other }
    let id = String(address.dropFirst(head.count))
    return chatIsId(id) ? .chat(id) : .other
}

/// True when the message box holds the line and nothing else. Line breaks (U+000A) at the
/// END are set aside: on 2026-12-15 a box holding only blanks was seen to end in them.
/// Whether a box holding text does too has NOT been seen; only a trial shows it. Nothing
/// else is trimmed and nothing before the line is allowed.
func holdsOnlyLine(_ value: String, _ line: String) -> Bool {
    var have = Array(value.unicodeScalars)
    while have.last == "\n" { have.removeLast() }
    return !line.isEmpty && have == Array(line.unicodeScalars)
}

enum Control: Equatable { case send, stop, approval, other }

/// One of a control's names as it was read: its words, no such name, or a read that failed.
enum Name: Equatable { case text(String), none, unread }

/// What a control is when its names may not all have been read. `nil` means it cannot be
/// told: a name was not read and what was read does not already call for a refusal. A
/// control that cannot be told may be a Stop or an approval, so the caller must refuse.
func controlKind(label: Name, title: Name) -> Control? {
    func words(_ name: Name) -> String? { if case .text(let has) = name { return has } else { return nil } }
    let known = controlKind(label: words(label), title: words(title))
    if known == .stop || known == .approval { return known }
    if label == .unread || title == .unread { return nil }
    return known
}

/// What a control inside the chat is, going by its label and title.
///
/// `send` is exactly "Send message" (seen 2026-12-15).
/// `stop` and `approval` are NOT observed shapes: no run has yet seen the chat in the middle
/// of a turn or waiting for an answer. The words below are a guess that errs towards
/// refusing. A card whose buttons carry none of these words is not caught by this rule.
func controlKind(label: String?, title: String?) -> Control {
    let names = [label, title].compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
        .filter { !$0.isEmpty }
    if names.isEmpty { return .other }
    if names.contains(where: { $0.hasPrefix("stop") || $0.contains("cancel generation") || $0.hasPrefix("interrupt") }) {
        return .stop
    }
    let asks = ["allow", "always allow", "deny", "don't allow", "don’t allow", "approve", "reject", "decline",
                "accept", "confirm", "grant", "yes", "no", "continue", "skip"]
    if names.contains(where: { name in asks.contains(where: { name == $0 || name.hasPrefix($0 + " ") }) }) {
        return .approval
    }
    if names.contains("send message") { return .send }
    return .other
}

/// What is known of the chat's controls at one moment.
struct Seen {
    var boxes = 0            // message boxes found
    var sends = 0            // "Send message" buttons found
    var stops = 0
    var approvals = 0
    var incomplete = false   // a part of the chat's tree was not read
}

/// The refusal that the chat's state calls for, or nil. Asked before the write and again
/// before the press. A tree that was not read in full cannot rule out an approval card.
func stateRefusal(_ seen: Seen) -> String? {
    if seen.stops > 0 { return "mid-turn" }
    if seen.approvals > 0 || seen.incomplete { return "waiting-approval" }
    return nil
}
