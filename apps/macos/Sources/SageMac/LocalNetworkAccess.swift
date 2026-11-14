import Darwin
import Foundation
import Security

/// Best-effort OS permission request from an explicit foreground network action.
/// UDP connect sends no datagram. Core still performs and verifies discovery.
enum LocalNetworkAccess {
    @MainActor static func requestFromUserAction() {
        var interfaces: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&interfaces) == 0, let first = interfaces else { return }
        defer { freeifaddrs(first) }
        var current: UnsafeMutablePointer<ifaddrs>? = first
        var attempted = Set<UInt32>()
        while let entry = current {
            defer { current = entry.pointee.ifa_next }
            guard attempted.count < 8, let raw = entry.pointee.ifa_addr,
                  raw.pointee.sa_family == sa_family_t(AF_INET6),
                  Int(raw.pointee.sa_len) >= MemoryLayout<sockaddr_in6>.size,
                  entry.pointee.ifa_flags & UInt32(IFF_UP | IFF_BROADCAST) == UInt32(IFF_UP | IFF_BROADCAST) else { continue }
            var address = UnsafeRawPointer(raw).load(as: sockaddr_in6.self)
            guard address.sin6_addr.__u6_addr.__u6_addr8.0 == 0xfe,
                  address.sin6_addr.__u6_addr.__u6_addr8.1 & 0xc0 == 0x80 else { continue }
            let scope = if_nametoindex(entry.pointee.ifa_name)
            guard scope != 0, attempted.insert(scope).inserted else { continue }
            address.sin6_scope_id = scope
            address.sin6_port = UInt16(9).bigEndian
            let randomized = withUnsafeMutableBytes(of: &address.sin6_addr) { bytes in
                SecRandomCopyBytes(kSecRandomDefault, 8, bytes.baseAddress!.advanced(by: 8)) == errSecSuccess
            }
            guard randomized else { return }
            let descriptor = Darwin.socket(AF_INET6, SOCK_DGRAM, 0)
            guard descriptor >= 0 else { continue }
            defer { Darwin.close(descriptor) }
            withUnsafePointer(to: &address) { pointer in
                pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { socketAddress in
                    _ = Darwin.connect(descriptor, socketAddress, socklen_t(MemoryLayout<sockaddr_in6>.size))
                }
            }
        }
    }
}
