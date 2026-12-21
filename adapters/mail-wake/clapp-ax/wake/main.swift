// clapp-ax-wake: Accessibility wake helper (Phase 1).
//
// It writes ONE fixed line into the message box of ONE named chat in the Claude desktop
// app and presses that chat's Send button, both as Accessibility elements.
//
// It never sends a key or mouse event, never touches the clipboard, never starts Claude,
// never brings a window forward, and never prints what the app told it. Its whole answer
// is one word in the file named by --out.
//
// What it changes in the Claude app:
//   1. AXManualAccessibility = true on the application (the app then shows its contents;
//      this lasts until Claude is quit);
//   2. the value of the message box of the named chat: REPLACED by the fixed line. Whatever
//      was in the box is lost. The owner decided this on 2026-12-15 ("If there is a draft
//      and it gets overwritten nothing is lost cause it wasnt sent");
//   3. one press of that chat's Send button, only when the box is then seen to hold the
//      line and nothing else. A draft is never sent.
//
//   clapp-ax-wake --out <full path> --chat <chat id> --line <the fixed line> [--hold-before-send]
//
// --hold-before-send is for an attended trial: everything up to the press is done, the
// press is not, and the answer is `held`.
//
// Answers. `sent`: the press was accepted. `uncertain`: the press was asked for and the
// app did not answer success, so it may or may not have happened. `held`: see above.
// Every other word is a refusal and Send was NOT pressed:
//   bad-line ax-denied not-running ax-unsupported unread-url other-chat waiting-approval
//   mid-turn no-box unread not-typed send-disabled
// After `not-typed` and `send-disabled` (and `held`) the box may hold the fixed line,
// unsent. No answer at all means the helper stopped somewhere unknown.
//
// NOT observed, so not relied on: what the chat looks like in the middle of a turn or
// while it waits for an approval. See controlKind in rules.swift.

import AppKit
import ApplicationServices

let bundleID = "com.anthropic.claudefordesktop"   // fixed: never an argument
let maxNodes = 40_000
let maxDepth = 80
let limit = 20.0   // seconds; no read is begun after it and no press is begun after it
/// Seconds on a clock that only goes forward (it is not moved by a change of the date).
func seconds() -> Double { return Double(DispatchTime.now().uptimeNanoseconds) / 1_000_000_000 }
func pause(_ time: Double) { Thread.sleep(forTimeInterval: time) }
let began = seconds()
func late() -> Bool { return seconds() - began > limit }

// ── Arguments, all checked before the Claude app is looked at ───────────────
var out = "", chat = "", line = "", hold = false, wrong = false
var arguments = Array(CommandLine.arguments.dropFirst())
while !arguments.isEmpty {
    let argument = arguments.removeFirst()
    switch argument {
    case "--out", "--chat", "--line":
        if arguments.isEmpty { wrong = true; break }
        let value = arguments.removeFirst()
        if argument == "--out" { out = value } else if argument == "--chat" { chat = value } else { line = value }
    case "--hold-before-send":
        hold = true
    default:
        if !argument.hasPrefix("-psn_") { wrong = true }
    }
}
if !out.hasPrefix("/") { exit(2) }   // nowhere to answer: nothing was looked at or changed

/// Give the one-word answer and stop.
func answer(_ word: String) -> Never {
    do {
        try (word + "\n").write(toFile: out, atomically: true, encoding: .utf8)
    } catch {
        exit(5)
    }
    exit(word == "sent" ? 0 : 1)
}

if wrong || !chatIsId(chat) || !lineIsFixed(line) { answer("bad-line") }
guard AXIsProcessTrusted() else { answer("ax-denied") }   // asks nothing, shows no dialog
guard let app = NSRunningApplication.runningApplications(withBundleIdentifier: bundleID).first else {
    answer("not-running")
}
let claude = AXUIElementCreateApplication(app.processIdentifier)
AXUIElementSetMessagingTimeout(claude, 3)

// ── Reading ─────────────────────────────────────────────────────────────────
/// Every read goes through here; none is made after the time limit.
func attribute(_ element: AXUIElement, _ name: String) -> (AXError, CFTypeRef?) {
    if late() { return (.cannotComplete, nil) }
    var value: CFTypeRef?
    let error = AXUIElementCopyAttributeValue(element, name as CFString, &value)
    return (error, value)
}

/// One of a control's names, keeping apart "it has none" and "it could not be read".
func name(_ element: AXUIElement, _ which: String) -> Name {
    let (error, value) = attribute(element, which)
    if error == .noValue || error == .attributeUnsupported { return .none }
    guard error == .success else { return .unread }
    guard let value else { return .none }
    if let string = value as? String { return .text(string) }
    return .unread
}

func text(_ element: AXUIElement, _ name: String) -> String? {
    let (error, value) = attribute(element, name)
    guard error == .success, let value else { return nil }
    if let string = value as? String { return string }
    if let url = value as? URL { return url.absoluteString }
    return nil
}

/// The children of an element: a list, `nil` for "this part was not read".
/// An element with none answers "no value" or "not supported"; that is an empty list.
func children(_ element: AXUIElement) -> [AXUIElement]? {
    let (error, value) = attribute(element, kAXChildrenAttribute)
    if error == .noValue || error == .attributeUnsupported { return [] }
    guard error == .success, let list = value as? [AXUIElement] else { return nil }
    return list
}

/// The outermost web areas of the app, and whether the search read everything.
func webAreas() -> (found: [AXUIElement], complete: Bool) {
    var found: [AXUIElement] = [], complete = true, nodes = 0
    func look(_ element: AXUIElement, _ depth: Int) {
        nodes += 1
        if nodes > maxNodes || late() { complete = false; return }
        let (error, value) = attribute(element, kAXRoleAttribute)
        guard error == .success, let role = value as? String else { complete = false; return }
        if role == "AXWebArea" { found.append(element); return }   // not looked into here
        if role == "AXMenuBar" { return }                          // menus hold no chat
        guard let below = children(element) else { complete = false; return }
        if depth >= maxDepth { if !below.isEmpty { complete = false }; return }
        for child in below { look(child, depth + 1) }
    }
    look(claude, 0)
    return (found, complete)
}

let pressing: Set<String> = ["AXButton", "AXMenuButton", "AXPopUpButton", "AXCheckBox", "AXRadioButton"]

/// Everything the rules need from inside one chat's web area, read afresh each time.
func scan(_ area: AXUIElement) -> (seen: Seen, box: AXUIElement?, send: AXUIElement?) {
    var seen = Seen(), box: AXUIElement?, send: AXUIElement?, nodes = 0
    func look(_ element: AXUIElement, _ depth: Int) {
        nodes += 1
        if nodes > maxNodes || late() { seen.incomplete = true; return }
        let (error, value) = attribute(element, kAXRoleAttribute)
        guard error == .success, let role = value as? String else { seen.incomplete = true; return }
        if role == "AXTextArea" {
            let classes = attribute(element, "AXDOMClassList").1 as? [String] ?? []
            if text(element, "AXDOMIdentifier") == "box" && classes.contains("ProseMirror") {
                seen.boxes += 1
                box = element
            }
            return   // the words inside the box are not walked
        }
        if pressing.contains(role) {
            switch controlKind(label: name(element, kAXDescriptionAttribute), title: name(element, kAXTitleAttribute)) {
            case .stop: seen.stops += 1
            case .approval: seen.approvals += 1
            case .send:
                if role == "AXButton" { seen.sends += 1; send = element } else { seen.approvals += 1 }
            case .other: break
            case nil: seen.incomplete = true   // a control that could not be told from a Stop or an approval
            }
        }
        guard let below = children(element) else { seen.incomplete = true; return }
        if depth >= maxDepth { if !below.isEmpty { seen.incomplete = true }; return }
        for child in below { look(child, depth + 1) }
    }
    look(area, 0)
    if seen.boxes != 1 { box = nil }
    if seen.sends != 1 { send = nil }
    return (seen, box, send)
}

/// Is this web area still showing the named chat? nil when it is, else the refusal.
func stillThisChat(_ area: AXUIElement) -> String? {
    switch chatShown(text(area, kAXURLAttribute)) {
    case .chat(let id): return id == chat ? nil : "other-chat"
    case .other: return "other-chat"
    case .unreadable: return "unread-url"
    }
}

func value(_ box: AXUIElement) -> String? {
    let (error, value) = attribute(box, kAXValueAttribute)
    guard error == .success, let string = value as? String else { return nil }
    return string
}

/// Send is enabled and offers a press. Each read must succeed, and the time limit is asked
/// again after each one: a read that ran past the limit does not count.
func ready(_ send: AXUIElement) -> Bool {
    let (error, value) = attribute(send, kAXEnabledAttribute)
    guard error == .success, let enabled = value as? NSNumber, enabled.boolValue, !late() else { return false }
    var names: CFArray?
    let listed = AXUIElementCopyActionNames(send, &names)
    guard !late(), listed == .success, let list = names as? [String] else { return false }
    return list.contains(kAXPressAction as String)
}

// ── 1. Ask the app to show its contents, and find the named chat ────────────
let asked = AXUIElementSetAttributeValue(claude, "AXManualAccessibility" as CFString, kCFBooleanTrue)
if asked == .apiDisabled { answer("ax-denied") }
var areas: [AXUIElement] = [], complete = false
for attempt in 0..<10 {   // the app builds its tree a moment after it is asked (seen: later than 1.5 s)
    if attempt > 0 { pause(0.6) }
    (areas, complete) = webAreas()
    if !areas.isEmpty || late() { break }
}
if areas.isEmpty { answer("ax-unsupported") }
var matching: [AXUIElement] = [], unread = !complete
for area in areas {
    switch chatShown(text(area, kAXURLAttribute)) {
    case .chat(let id): if id == chat { matching.append(area) }
    case .other: break
    case .unreadable: unread = true
    }
}
// The named chat must be the ONLY one it could be. Two windows showing it, a part of the
// app that was not read, or a web area whose address was not read: any of these means
// that is not known, also when one matching chat was found.
if matching.count > 1 || unread { answer("unread-url") }
guard let area = matching.first else { answer("other-chat") }

// ── 2. The chat's state and its message box, before anything is written ─────
let before = scan(area)
if let refusal = stateRefusal(before.seen) { answer(refusal) }
guard let box = before.box else { answer("no-box") }
var settable: DarwinBoolean = false
guard value(box) != nil, !late(),
      AXUIElementIsAttributeSettable(box, kAXValueAttribute as CFString, &settable) == .success, settable.boolValue else {
    answer("unread")
}
if let refusal = stillThisChat(area) { answer(refusal) }

// ── 3. Write the line into that box. What the box held is replaced. ─────────
if late() { answer("ax-unsupported") }
if AXUIElementSetAttributeValue(box, kAXValueAttribute as CFString, line as CFString) != .success {
    answer("not-typed")
}

// ── 4. See the line in the box and Send ready, the chat still idle and the same ──
var now = before, typed = false
for attempt in 0..<10 {
    pause(attempt == 0 ? 0.2 : 0.3)
    now = scan(area)
    typed = false
    if let held = now.box, CFEqual(held, box), let has = value(held) { typed = holdsOnlyLine(has, line) }
    if typed, let send = now.send, ready(send) { break }
    if late() { break }
}
if let refusal = stateRefusal(now.seen) { answer(refusal) }
if !typed { answer("not-typed") }
guard let send = now.send, ready(send) else { answer("send-disabled") }

// The last look, directly before the press: same chat, same box, the line and nothing else.
if let refusal = stillThisChat(area) { answer(refusal) }
guard let has = value(box), holdsOnlyLine(has, line) else { answer("not-typed") }
if late() || !ready(send) { answer("send-disabled") }
if hold { answer("held") }

// ── 5. Press that Send button, as an element ────────────────────────────────
if late() { answer("send-disabled") }   // asked again here: nothing stands between this and the press
let pressed = AXUIElementPerformAction(send, kAXPressAction as CFString)
if pressed == .success { answer("sent") }
if pressed == .actionUnsupported { answer("send-disabled") }   // the app says it has no such action: not pressed
answer("uncertain")
