use anyhow::{Result, bail, ensure};
use std::net::Ipv4Addr;
use windows::Win32::{
    NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
    Networking::WinSock::{AF_INET, SOCKADDR_IN},
};

#[derive(Clone, Copy)]
pub(super) struct Network {
    pub ip: Ipv4Addr,
    prefix: u8,
}

impl Network {
    pub fn allows(self, peer: Ipv4Addr) -> bool {
        let mask = u32::MAX << (32 - self.prefix);
        let local = u32::from(self.ip) & mask;
        let remote = u32::from(peer);
        (remote & mask) == local && remote != local && remote != (local | !mask)
    }
}

// Use the adapter itself, not a route to a public host or a hard-coded gateway.
pub(super) fn detect() -> Result<Network> {
    let mut size = 16384;
    for _ in 0..3 {
        let mut storage =
            vec![IP_ADAPTER_ADDRESSES_LH::default(); (size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>())];
        let mut ptr = storage.as_mut_ptr();
        // SAFETY: storage is aligned and sized for the OS buffer. All list nodes,
        // socket addresses and names are consumed before storage is dropped.
        unsafe {
            let result = GetAdaptersAddresses(
                AF_INET.0.into(),
                GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST,
                None,
                Some(ptr),
                &mut size,
            );
            if result == 111 {
                continue;
            }
            ensure!(result == 0, "读取网卡失败 ({result})");
            while let Some(nic) = ptr.as_ref() {
                ptr = nic.Next;
                if nic.OperStatus != IfOperStatusUp
                    || nic.FriendlyName.is_null()
                    || !nic
                        .FriendlyName
                        .to_string()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .contains("easytier")
                {
                    continue;
                }
                let mut addr = nic.FirstUnicastAddress;
                while let Some(a) = addr.as_ref() {
                    addr = a.Next;
                    let prefix = a.OnLinkPrefixLength;
                    if !(1..=30).contains(&prefix)
                        || a.Address.lpSockaddr.is_null()
                        || a.Address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32
                    {
                        continue;
                    }
                    let socket = &*a.Address.lpSockaddr.cast::<SOCKADDR_IN>();
                    if socket.sin_family != AF_INET {
                        continue;
                    }
                    let ip = Ipv4Addr::from(socket.sin_addr.S_un.S_addr.to_ne_bytes());
                    if !ip.is_link_local() && !ip.is_loopback() && !ip.is_unspecified() {
                        return Ok(Network { ip, prefix });
                    }
                }
            }
        }
        break;
    }
    bail!("找不到 EasyTier 网卡，请先连接 EasyTier 或切换到 LiveKit")
}

// Route labels are optional. Never infer "direct" from an ICE host candidate:
// EasyTier can forward that same address over a relay.
pub(super) async fn routes() -> std::collections::HashMap<Ipv4Addr, bool> {
    use std::path::PathBuf;
    let mut paths = Vec::new();
    if let Some(path) = std::env::var_os("LOOPCAST_EASYTIER_CLI") {
        paths.push(PathBuf::from(path));
    }
    if let Ok(exe) = std::env::current_exe() {
        paths.push(exe.with_file_name("easytier-cli.exe"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path).map(|d| d.join("easytier-cli.exe")));
    }
    let Some(cli) = paths.into_iter().find(|p| p.is_absolute() && p.is_file()) else {
        return Default::default();
    };
    let mut cmd = tokio::process::Command::new(cli);
    cmd.args(["-o", "json", "peer"])
        .creation_flags(0x08000000)
        .kill_on_drop(true);
    let Ok(Ok(output)) = tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output()).await else {
        return Default::default();
    };
    if !output.status.success() {
        return Default::default();
    }
    parse_routes(&output.stdout)
}
fn parse_routes(data: &[u8]) -> std::collections::HashMap<Ipv4Addr, bool> {
    let rows: Vec<serde_json::Value> = serde_json::from_slice(data).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            let ip = r["ipv4"].as_str()?.parse().ok()?;
            let cost = r["cost"].as_str()?.to_ascii_lowercase();
            let direct = if cost == "p2p" {
                true
            } else if cost.starts_with("relay") {
                false
            } else {
                return None;
            };
            Some((ip, direct))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_unicast_inside_adapter_subnet() {
        let net = Network {
            ip: Ipv4Addr::new(10, 10, 10, 1),
            prefix: 24,
        };
        assert!(net.allows(Ipv4Addr::new(10, 10, 10, 5)));
        for addr in ["127.0.0.1", "10.10.11.2", "10.10.10.0", "10.10.10.255"] {
            assert!(!net.allows(addr.parse().unwrap()));
        }
    }
    #[test]
    fn route_labels_require_easytier_evidence() {
        let routes=parse_routes(br#"[{"ipv4":"10.0.0.1","cost":"Local"},{"ipv4":"10.0.0.2","cost":"p2p"},{"ipv4":"10.0.0.3","cost":"relay(1)"},{"ipv4":"10.0.0.4","cost":"?"}]"#);
        assert_eq!(routes.len(), 2);
        assert!(routes[&Ipv4Addr::new(10, 0, 0, 2)]);
        assert!(!routes[&Ipv4Addr::new(10, 0, 0, 3)]);
    }
}
