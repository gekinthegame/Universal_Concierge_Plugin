// clapp-ax-probe: Phase 0A read-only Accessibility probe.
//
// OBSERVATION ONLY. It reads what the Claude desktop app shows to macOS
// Accessibility and writes a report. It never sets a value on any element,
// never performs an action (no press, no focus, no raise), never posts a key
// or mouse event, never touches the clipboard and never launches Claude.
//
// The ONE thing it can change, and only when started with --enable-tree: it
// sets AXManualAccessibility = true on the Claude application element. That
// asks the app (Electron) to build its accessibility tree. It stays on until
// Claude is quit; --disable-tree asks for it to be turned off again and the
// report says what happened.
//
// What the report holds: roles, sub-roles, labels of controls (buttons, text
// boxes, web areas), the address a web area shows, and for a text box only
// the LENGTH of its value and whether that value is empty or a line break.
// It never writes the text of a conversation or of a draft.
//
//   clapp-ax-probe --out <full path> [--enable-tree | --disable-tree]
//
// Exit: 0 observed in full; 7 observed in part (the report says where it stopped);
// 3 no permission; 4 Claude not open; 2 wrong arguments; 5 the report file could not
// be written (nothing was read or changed); 6 the report could not be saved.

import AppKit
import ApplicationServices

let bundleID = "com.anthropic.claudefordesktop"   // fixed: never an argument
let maxNodes = 40_000
let maxDepth = 60
let deadline = Date().addingTimeInterval(25)

var lines: [String] = []
func say(_ text: String) { lines.append(text) }

var stopped = ""        // why the read is not complete; "" while it is
var depthCut = 0        // elements whose children were not read because of maxDepth
var unreadChildren = 0  // elements whose list of children the app did not give
var unreadRoles = 0     // elements whose role the app did not give

/// Every read of the app goes through here, and none is made after the time limit.
func attribute(_ element: AXUIElement, _ name: String) -> (AXError, CFTypeRef?) {
    if Date() > deadline {
        if stopped.isEmpty { stopped = "stopped at the time limit" }
        return (.cannotComplete, nil)
    }
    var value: CFTypeRef?
    let error = AXUIElementCopyAttributeValue(element, name as CFString, &value)
    return (error, value)
}

func text(_ element: AXUIElement, _ name: String) -> String? {
    let (error, value) = attribute(element, name)
    guard error == .success, let value else { return nil }
    if let string = value as? String { return string }
    if let url = value as? URL { return url.absoluteString }
    return nil
}

func short(_ value: String?, _ limit: Int = 80) -> String {
    guard let value else { return "-" }
    let flat = value.replacingOccurrences(of: "\n", with: "\\n")
    return flat.count > limit ? String(flat.prefix(limit)) + "…" : flat
}

/// A text box's value is never written: only what kind of thing it is.
func valueShape(_ element: AXUIElement) -> String {
    let (error, value) = attribute(element, kAXValueAttribute)
    if error != .success { return "value: unreadable (AXError \(error.rawValue))" }
    guard let value else { return "value: missing" }
    guard let string = value as? String else { return "value: not text" }
    if string.isEmpty { return "value: empty text" }
    // A value made only of white space is written out as code points (numbers, never
    // words), so that the box's states can be compared. It does not promise that an empty
    // box and a line break that was typed read differently; they may read the same.
    let scalars = Array(string.unicodeScalars)
    if scalars.allSatisfy({ $0.properties.isWhitespace }) {
        let shown = scalars.prefix(16).map { String(format: "U+%04X", $0.value) }.joined(separator: " ")
        let more = scalars.count > 16 ? " and \(scalars.count - 16) more" : ""
        let kind = scalars.allSatisfy({ $0 == "\n" || $0 == "\r" }) ? "line break(s) only" : "blank character(s) only"
        return "value: \(scalars.count) \(kind): \(shown)\(more)"
    }
    return "value: text of \(scalars.count) code points"
}

func flag(_ element: AXUIElement, _ name: String) -> String {
    let (error, value) = attribute(element, name)
    guard error == .success, let value else { return "-" }
    if let number = value as? NSNumber { return number.boolValue ? "yes" : "no" }
    return "?"
}

func actions(_ element: AXUIElement) -> String {
    if Date() > deadline { return "-" }
    var names: CFArray?
    guard AXUIElementCopyActionNames(element, &names) == .success, let list = names as? [String] else { return "-" }
    return list.joined(separator: ",")
}

func settable(_ element: AXUIElement, _ name: String) -> String {
    if Date() > deadline { return "unknown" }
    var answer: DarwinBoolean = false
    let error = AXUIElementIsAttributeSettable(element, name as CFString, &answer)
    return error == .success ? (answer.boolValue ? "yes" : "no") : "unknown"
}

let controls: Set<String> = ["AXButton", "AXTextArea", "AXTextField", "AXWebArea", "AXWindow", "AXMenuButton",
                             "AXPopUpButton", "AXCheckBox", "AXRadioButton", "AXLink", "AXComboBox"]
var seen = 0, written = 0, webAreas = 0, textBoxes = 0, counts: [String: Int] = [:]

func walk(_ element: AXUIElement, _ depth: Int, _ inWeb: Bool) {
    if !stopped.isEmpty { return }
    if seen >= maxNodes { stopped = "stopped at \(maxNodes) elements"; return }
    if Date() > deadline { if stopped.isEmpty { stopped = "stopped at the time limit" }; return }
    seen += 1
    let asked = attribute(element, kAXRoleAttribute)
    let role = (asked.0 == .success ? asked.1 as? String : nil) ?? "?"
    if role == "?" { unreadRoles += 1 }   // without its role an element's line cannot be chosen
    counts[role, default: 0] += 1
    var nowInWeb = inWeb
    let pad = String(repeating: " ", count: min(depth, 30))
    if role == "AXWebArea" {
        webAreas += 1; nowInWeb = true
        say("\(pad)WEB AREA  url: \(short(text(element, kAXURLAttribute), 200))  title: \(short(text(element, kAXTitleAttribute)))")
        written += 1
    } else if role == "AXWindow" {
        say("\(pad)WINDOW  title: \(short(text(element, kAXTitleAttribute)))  main: \(flag(element, kAXMainAttribute))  document: \(short(text(element, kAXDocumentAttribute), 200))")
        written += 1
    } else if role == "AXTextArea" || role == "AXTextField" || role == "AXComboBox" {
        textBoxes += 1
        say("\(pad)\(role)  label: \(short(text(element, kAXDescriptionAttribute)))  title: \(short(text(element, kAXTitleAttribute)))  placeholder: \(short(text(element, kAXPlaceholderValueAttribute)))  \(valueShape(element))  value settable: \(settable(element, kAXValueAttribute))  focused: \(flag(element, kAXFocusedAttribute))  enabled: \(flag(element, kAXEnabledAttribute))  subrole: \(short(text(element, kAXSubroleAttribute)))  dom id: \(short(text(element, "AXDOMIdentifier")))  dom classes: \(domClasses(element))  actions: \(actions(element))")
        written += 1
    } else if nowInWeb && controls.contains(role) && role != "AXLink" {
        // Labels of controls only (Send, Stop, Approve…), never the words of a message.
        say("\(pad)\(role)  label: \(short(text(element, kAXDescriptionAttribute)))  title: \(short(text(element, kAXTitleAttribute)))  enabled: \(flag(element, kAXEnabledAttribute))  dom id: \(short(text(element, "AXDOMIdentifier")))  actions: \(actions(element))")
        written += 1
    }
    let (error, value) = attribute(element, kAXChildrenAttribute)
    // An element with no children answers "no value" or "not supported". Any other
    // failure means a part of the tree below here was NOT read.
    if error != .success && error != .noValue && error != .attributeUnsupported {
        unreadChildren += 1
        return
    }
    if error != .success { return }   // a leaf: the two answers named above
    // "Success" with nothing, or with something that is not a list of elements, is
    // not a leaf either: what is below was not read.
    guard let children = value as? [AXUIElement] else {
        unreadChildren += 1
        return
    }
    if depth >= maxDepth {
        if !children.isEmpty { depthCut += 1 }
        return
    }
    for child in children { walk(child, depth + 1, nowInWeb) }
}

func domClasses(_ element: AXUIElement) -> String {
    let (error, value) = attribute(element, "AXDOMClassList")
    guard error == .success, let list = value as? [String] else { return "-" }
    return short(list.joined(separator: " "), 120)
}

// ── Arguments: all checked, and the report file proven writable, BEFORE Claude is touched ──
var out = "", tree = "", wrong = ""
var arguments = Array(CommandLine.arguments.dropFirst())
while !arguments.isEmpty {
    let argument = arguments.removeFirst()
    switch argument {
    case "--out":
        if arguments.isEmpty { wrong = "--out needs a file" } else { out = arguments.removeFirst() }
    case "--enable-tree", "--disable-tree":
        if !tree.isEmpty { wrong = "give only one of --enable-tree and --disable-tree" }
        tree = argument
    default:
        if !argument.hasPrefix("-psn_") { wrong = "an argument this program does not know was given" }
    }
}
if wrong.isEmpty && !out.hasPrefix("/") { wrong = "--out must be given, as a full path" }
if !wrong.isEmpty {
    let said = "clapp-ax-probe: \(wrong). Nothing was read or changed.\n"
    FileHandle.standardError.write(said.data(using: .utf8)!)
    // An earlier report at that path must not be left to look like this run's.
    if out.hasPrefix("/") { try? said.write(toFile: out, atomically: true, encoding: .utf8) }
    exit(2)
}
let unfinished = "clapp-ax-probe: this run did NOT finish. Nothing below this line is a report.\n"
// An earlier report at this path must not be taken for this run's: it is replaced now.
do {
    try unfinished.write(toFile: out, atomically: true, encoding: .utf8)
} catch {
    FileHandle.standardError.write("clapp-ax-probe: the report file cannot be written. Nothing was read or changed.\n".data(using: .utf8)!)
    exit(5)
}

/// Write the report and stop. A report that cannot be saved is a failure (exit 6),
/// whatever the run itself found.
func finish(_ code: Int32) -> Never {
    let report = lines.joined(separator: "\n") + "\n"
    do {
        try report.write(toFile: out, atomically: true, encoding: .utf8)
    } catch {
        FileHandle.standardError.write("clapp-ax-probe: the report could not be saved.\n".data(using: .utf8)!)
        exit(6)
    }
    exit(code)
}

say("clapp-ax-probe: observation only. It sets no value, presses nothing, sends no key.")
say("started as: \(CommandLine.arguments[0])")
say("parent process id: \(getppid())")
let trusted = AXIsProcessTrusted()   // asks nothing of the owner, shows no dialog
say("Accessibility permission for this program: \(trusted ? "granted" : "NOT granted")")
guard trusted else {
    say("result: ax-denied. Nothing was read.")
    finish(3)
}
let running = NSRunningApplication.runningApplications(withBundleIdentifier: bundleID)
guard let app = running.first else {
    say("result: not-running. Claude is not open; it was not started.")
    finish(4)
}
say("Claude is running (\(running.count) process(es) with that identifier); frontmost: \(app.isActive ? "yes" : "no"); hidden: \(app.isHidden ? "yes" : "no")")
let claude = AXUIElementCreateApplication(app.processIdentifier)
AXUIElementSetMessagingTimeout(claude, 3)

let manual = "AXManualAccessibility"
func treeState() -> String {
    let (error, value) = attribute(claude, manual)
    if error != .success { return "unreadable (AXError \(error.rawValue))" }
    if let number = value as? NSNumber { return number.boolValue ? "on" : "off" }
    return "not a yes/no value"
}
say("\(manual) before: \(treeState())")
if tree == "--enable-tree" || tree == "--disable-tree" {
    let wanted: CFBoolean = tree == "--enable-tree" ? kCFBooleanTrue : kCFBooleanFalse
    let error = AXUIElementSetAttributeValue(claude, manual as CFString, wanted)
    say("asked for \(manual) = \(tree == "--enable-tree" ? "true" : "false"): \(error == .success ? "accepted" : "refused (AXError \(error.rawValue))")")
    Thread.sleep(forTimeInterval: 1.5)   // the app builds or drops the tree
    say("\(manual) after: \(treeState())")
} else {
    say("\(manual) was not changed (no --enable-tree)")
}

let focused = attribute(claude, kAXFocusedUIElementAttribute)
if focused.0 == .success, let value = focused.1, CFGetTypeID(value) == AXUIElementGetTypeID() {
    say("focused element role: \(text(value as! AXUIElement, kAXRoleAttribute) ?? "?")")
} else {
    say("focused element: none readable (AXError \(focused.0.rawValue))")
}
say("")
walk(claude, 0, false)
say("")
say("elements seen: \(seen); lines written: \(written); web areas: \(webAreas); text boxes: \(textBoxes)")
say("roles seen: " + counts.sorted { $0.value > $1.value }.prefix(25).map { "\($0.key) \($0.value)" }.joined(separator: ", "))
if depthCut > 0 { say("NOT COMPLETE: \(depthCut) element(s) at depth \(maxDepth) had children that were not read") }
if !stopped.isEmpty { say("NOT COMPLETE: \(stopped); elements after that point are missing, and a line just before it may hold '-' where the app was not asked") }
if unreadChildren > 0 { say("NOT COMPLETE: the app did not give the children of \(unreadChildren) element(s); everything below them is missing") }
if unreadRoles > 0 { say("NOT COMPLETE: the app did not give the role of \(unreadRoles) element(s); a control among them would have no line") }
let partial = depthCut > 0 || !stopped.isEmpty || unreadChildren > 0 || unreadRoles > 0
say(partial ? "result: observed-partial" : "result: observed")
finish(partial ? 7 : 0)
