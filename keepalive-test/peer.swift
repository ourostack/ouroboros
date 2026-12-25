// Opens idle TCP connections two ways, Network.framework ("nw") and an ordinary socket ("bsd"), and prints what the program itself hears.
// Peer: an MQTT broker told not to expect a client keepalive, so a connection can sit silent and still answer a ping on request.
// Commands on stdin: open <nw|bsd> <name>, ping <name>.
import Foundation
import Network

setvbuf(stdout, nil, _IOLBF, 0)
let host = CommandLine.arguments[1], port = UInt16(CommandLine.arguments[2])!
let clock = DateFormatter(); clock.dateFormat = "HH:mm:ss.SSS"; clock.timeZone = TimeZone(identifier: "UTC")
let lock = NSLock()
func say(_ s: String) { lock.lock(); print(clock.string(from: Date()), "APP", s); lock.unlock() }
func hello(_ name: String) -> Data {
  let id = Array("ka\(UInt32.random(in: 0...UInt32.max))".utf8)
  var body: [UInt8] = [0, 4, 0x4d, 0x51, 0x54, 0x54, 4, 2, 0, 0, 0, UInt8(id.count)]; body += id
  return Data([0x10, UInt8(body.count)] + body)
}
let ping = Data([0xc0, 0])
var senders: [String: (Data) -> Void] = [:]
let q = DispatchQueue(label: "nw")

func openNW(_ name: String) {
  let c = NWConnection(host: .init(host), port: .init(rawValue: port)!, using: .tcp)
  func read() {
    c.receive(minimumIncompleteLength: 1, maximumLength: 4096) { d, _, done, err in
      if let d, !d.isEmpty { say("\(name) received \(d.count) bytes") }
      if let err { say("\(name) HEARD receive error: \(err)"); return }
      if done { say("\(name) HEARD end of stream"); return }
      read()
    }
  }
  c.stateUpdateHandler = { s in
    say("\(name) state \(s)")
    if case .ready = s {
      if case let .hostPort(_, p)? = c.currentPath?.localEndpoint { say("\(name) localport \(p)") }
      c.send(content: hello(name), completion: .contentProcessed { _ in }); read()
    }
  }
  c.viabilityUpdateHandler = { say("\(name) viable \($0)") }
  senders[name] = { d in c.send(content: d, completion: .contentProcessed { e in say("\(name) send result \(e.map { "\($0)" } ?? "ok")") }) }
  c.start(queue: q)
}

func openBSD(_ name: String) {
  Thread.detachNewThread {
    var hints = addrinfo(ai_flags: 0, ai_family: AF_INET, ai_socktype: SOCK_STREAM, ai_protocol: 0, ai_addrlen: 0, ai_canonname: nil, ai_addr: nil, ai_next: nil)
    var info: UnsafeMutablePointer<addrinfo>?
    guard getaddrinfo(host, String(port), &hints, &info) == 0, let a = info else { say("\(name) no address"); return }
    let fd = socket(AF_INET, SOCK_STREAM, 0)
    guard connect(fd, a.pointee.ai_addr, a.pointee.ai_addrlen) == 0 else { say("\(name) connect failed \(errno)"); return }
    var me = sockaddr_in(); var n = socklen_t(MemoryLayout<sockaddr_in>.size)
    withUnsafeMutablePointer(to: &me) { p in p.withMemoryRebound(to: sockaddr.self, capacity: 1) { _ = getsockname(fd, $0, &n) } }
    say("\(name) localport \(UInt16(bigEndian: me.sin_port))")
    let put: (Data) -> Void = { d in let r = d.withUnsafeBytes { write(fd, $0.baseAddress, d.count) }; say("\(name) send result \(r < 0 ? String(cString: strerror(errno)) : "ok")") }
    q.async { senders[name] = put }
    put(hello(name))
    var buf = [UInt8](repeating: 0, count: 4096)
    while true {
      let r = read(fd, &buf, buf.count)
      if r > 0 { say("\(name) received \(r) bytes"); continue }
      say("\(name) HEARD \(r == 0 ? "end of stream" : "receive error: " + String(cString: strerror(errno)))"); return
    }
  }
}

Thread.detachNewThread {
  while let line = readLine() {
    let w = line.split(separator: " ").map(String.init)
    if w.first == "open", w.count == 3 { q.async { w[1] == "nw" ? openNW(w[2]) : openBSD(w[2]) } }
    if w.first == "ping", w.count == 2 { q.async { say("\(w[1]) ping"); senders[w[1]]?(ping) } }
  }
  exit(0)
}
dispatchMain()
