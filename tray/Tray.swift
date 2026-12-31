// mac-everything menu bar controller.
//
// A tiny AppKit agent (no Dock icon) that shows index status and drives the
// daemon over its loopback HTTP API. Built by scripts/install.sh with swiftc.

import AppKit
import Foundation

let dataDir = "\(NSHomeDirectory())/Library/Application Support/mac-everything"
let label = "com.maceverything.daemon"

func readEndpoint() -> (Int, String)? {
    let path = "\(dataDir)/endpoint.json"
    guard let data = try? Data(contentsOf: URL(fileURLWithPath: path)),
          let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
          let port = obj["port"] as? Int,
          let token = obj["token"] as? String else { return nil }
    return (port, token)
}

func api(_ path: String) -> [String: Any]? {
    guard let (port, token) = readEndpoint(),
          let url = URL(string: "http://127.0.0.1:\(port)\(path)") else { return nil }
    var req = URLRequest(url: url)
    req.timeoutInterval = 1.5
    req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
    let sem = DispatchSemaphore(value: 0)
    var out: [String: Any]? = nil
    URLSession.shared.dataTask(with: req) { data, _, _ in
        if let d = data {
            out = (try? JSONSerialization.jsonObject(with: d)) as? [String: Any]
        }
        sem.signal()
    }.resume()
    _ = sem.wait(timeout: .now() + 2.0)
    return out
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    var item: NSStatusItem!
    var statusLine: NSMenuItem!
    var pauseItem: NSMenuItem!
    var timer: Timer?
    var paused = false

    func applicationDidFinishLaunching(_ note: Notification) {
        NSApp.setActivationPolicy(.accessory)
        item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        if let button = item.button {
            if let img = NSImage(systemSymbolName: "magnifyingglass", accessibilityDescription: "mac-everything") {
                img.isTemplate = true
                button.image = img
            } else {
                button.title = "me"
            }
            button.toolTip = "mac-everything"
        }

        let menu = NSMenu()
        statusLine = NSMenuItem(title: "正在连接…", action: nil, keyEquivalent: "")
        statusLine.isEnabled = false
        menu.addItem(statusLine)
        menu.addItem(.separator())

        pauseItem = NSMenuItem(title: "暂停监视", action: #selector(togglePause), keyEquivalent: "")
        pauseItem.target = self
        menu.addItem(pauseItem)

        let rebuild = NSMenuItem(title: "重建索引…", action: #selector(rebuild), keyEquivalent: "")
        rebuild.target = self
        menu.addItem(rebuild)

        let openData = NSMenuItem(title: "打开数据目录", action: #selector(openDataDir), keyEquivalent: "")
        openData.target = self
        menu.addItem(openData)

        menu.addItem(.separator())
        let quit = NSMenuItem(title: "隐藏菜单栏图标", action: #selector(quit), keyEquivalent: "q")
        quit.target = self
        menu.addItem(quit)

        item.menu = menu
        timer = Timer.scheduledTimer(withTimeInterval: 5.0, repeats: true) { _ in self.refresh() }
        refresh()
    }

    func refresh() {
        DispatchQueue.global(qos: .utility).async {
            let h = api("/health")
            DispatchQueue.main.async {
                guard let h = h, let entries = h["entries"] as? Int else {
                    self.statusLine.title = "搜索服务未运行"
                    return
                }
                let age = h["index_age_s"] as? Int ?? 0
                let overlay = h["overlay_entries"] as? Int ?? 0
                var line = "已索引 \(entries) 条 · 更新于 \(age)s 前"
                if overlay > 0 { line += " · 增量 \(overlay)" }
                if (h["rebuilding"] as? Bool ?? false) { line += " · 后台重建中" }
                if (h["rescan_needed"] as? Bool ?? false) { line += " · 需要重建" }
                self.statusLine.title = line
                self.paused = (h["paused"] as? Bool) ?? false
                self.pauseItem.title = self.paused ? "继续监视" : "暂停监视"
            }
        }
    }

    @objc func togglePause() {
        let want = !paused
        DispatchQueue.global(qos: .userInitiated).async {
            _ = api(want ? "/pause" : "/resume")
            DispatchQueue.main.async { self.refresh() }
        }
    }

    @objc func rebuild() {
        // Ask the daemon to rebuild in the background; queries keep being
        // served from the old index until the new one swaps in.
        DispatchQueue.global(qos: .userInitiated).async {
            _ = api("/rebuild")
            DispatchQueue.main.async { self.refresh() }
        }
        statusLine.title = "后台重建中（不影响搜索）…"
    }

    @objc func openDataDir() {
        NSWorkspace.shared.open(URL(fileURLWithPath: dataDir))
    }

    @objc func quit() {
        NSApp.terminate(nil)
    }
}

let app = NSApplication.shared
let delegate = AppDelegate()
app.delegate = delegate
app.run()
