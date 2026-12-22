use anyhow::anyhow;
use dns_parser::{Builder, Packet, QueryClass, QueryType, RData, ResponseCode};
use serde::Deserialize;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;
use tokio::net::UdpSocket;

use rustp2p_core::socket::LocalInterface;

pub async fn dns_query_txt(
    domain: &str,
    mut name_servers: Vec<String>,
    default_interface: &Option<LocalInterface>,
) -> io::Result<Vec<String>> {
    let mut err: Option<io::Error> = None;
    if name_servers.is_empty() {
        name_servers.push("223.5.5.5:53".into());
        name_servers.push("114.114.114.114:53".into());
    }
    for name_server in name_servers {
        match txt_dns(domain, name_server, default_interface).await {
            Ok(addr) => {
                if !addr.is_empty() {
                    return Ok(addr);
                }
            }
            Err(e) => {
                err.replace(e);
            }
        }
        continue;
    }
    if let Some(e) = err {
        Err(e)
    } else {
        Err(io::Error::other(format!("DNS query failed {domain:?}")))
    }
}
pub async fn dns_query_all(
    domain: &str,
    name_servers: &Vec<String>,
    default_interface: &Option<LocalInterface>,
) -> anyhow::Result<Vec<IpAddr>> {
    match IpAddr::from_str(domain) {
        Ok(addr) => {
            let (addrs, fake_count) = filter_rfc2544_fake_ips([addr]);
            if addrs.is_empty() {
                return Err(anyhow::anyhow!(
                    "DNS address {domain:?} is an RFC 2544 benchmark (fake) address"
                ));
            }
            debug_assert_eq!(fake_count, 0);
            Ok(addrs)
        }
        Err(_) => {
            if name_servers.is_empty() {
                let resolved: Vec<IpAddr> = tokio::net::lookup_host((domain, 0))
                    .await
                    .map_err(|e| io::Error::other(format!("DNS query failed: {domain:?},{e:?}")))?
                    .map(|addr| addr.ip())
                    .collect();
                let (addrs, fake_count) = filter_rfc2544_fake_ips(resolved);
                if addrs.is_empty() {
                    if fake_count > 0 {
                        return resolve_via_trusted_doh(domain).await.map_err(|error| {
                            anyhow::anyhow!(
                                "DNS query for {domain:?} returned only RFC 2544 benchmark (fake) addresses; trusted fallback failed: {error:#}"
                            )
                        });
                    }
                    return Err(anyhow::anyhow!(
                        "DNS query for {domain:?} returned no addresses"
                    ));
                }
                return Ok(addrs);
            }

            let mut err: Option<io::Error> = None;
            let mut saw_fake_ip = false;
            for name_server in name_servers {
                let th1 = {
                    let host = domain.to_string();
                    let name_server = name_server.clone();
                    let default_interface = default_interface.clone();
                    tokio::spawn(a_dns(host, name_server, default_interface.clone()))
                };
                let th2 = {
                    let host = domain.to_string();
                    let name_server = name_server.clone();
                    let default_interface = default_interface.clone();
                    tokio::spawn(aaaa_dns(host, name_server, default_interface.clone()))
                };
                let mut addr = Vec::new();
                match th1.await? {
                    Ok(rs) => {
                        for ip in rs {
                            addr.push(IpAddr::V4(ip));
                        }
                    }
                    Err(e) => {
                        err.replace(e);
                    }
                }
                match th2.await? {
                    Ok(rs) => {
                        for ip in rs {
                            addr.push(IpAddr::V6(ip));
                        }
                    }
                    Err(e) => {
                        if addr.is_empty() {
                            err.replace(e);
                            continue;
                        }
                    }
                }
                let (addr, fake_count) = filter_rfc2544_fake_ips(addr);
                saw_fake_ip |= fake_count > 0;
                if addr.is_empty() {
                    continue;
                }
                return Ok(addr);
            }
            if saw_fake_ip {
                return resolve_via_trusted_doh(domain).await.map_err(|error| {
                    anyhow::anyhow!(
                        "DNS query for {domain:?} returned only RFC 2544 benchmark (fake) addresses; trusted fallback failed: {error:#}"
                    )
                });
            }
            if let Some(e) = err {
                Err(e.into())
            } else {
                Err(anyhow!("DNS query failed {domain:?}"))
            }
        }
    }
}

/// Returns DNS results that are safe to use as network endpoints.
///
/// RFC 2544 reserves `198.18.0.0/15` and `2001:2::/48` for benchmark
/// networks. DNS interception software commonly uses these ranges for
/// synthetic answers, so they must never be passed to a connection attempt.
fn filter_rfc2544_fake_ips<I>(addrs: I) -> (Vec<IpAddr>, usize)
where
    I: IntoIterator<Item = IpAddr>,
{
    let mut filtered = Vec::new();
    let mut fake_count = 0;
    for addr in addrs {
        if is_rfc2544_fake_ip(addr) {
            fake_count += 1;
        } else {
            filtered.push(addr);
        }
    }
    (filtered, fake_count)
}

fn is_rfc2544_fake_ip(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => {
            let octets = addr.octets();
            octets[0] == 198 && (18..=19).contains(&octets[1])
        }
        IpAddr::V6(addr) => {
            let segments = addr.segments();
            segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0
        }
    }
}

#[derive(Deserialize)]
struct DohResponse {
    #[serde(rename = "Answer")]
    answer: Option<Vec<DohAnswer>>,
}

#[derive(Deserialize)]
struct DohAnswer {
    #[serde(rename = "type")]
    record_type: u16,
    data: String,
}

async fn resolve_via_trusted_doh(domain: &str) -> anyhow::Result<Vec<IpAddr>> {
    let resolvers = [
        ("dns.google", SocketAddr::from(([8, 8, 8, 8], 443))),
        ("cloudflare-dns.com", SocketAddr::from(([1, 1, 1, 1], 443))),
    ];
    let mut errors = Vec::new();
    for (host, address) in resolvers {
        match resolve_via_doh_endpoint(host, address, domain).await {
            Ok(addrs) if !addrs.is_empty() => {
                log::warn!(
                    "system DNS returned benchmark addresses for {domain:?}; using trusted DoH resolver {host}"
                );
                return Ok(addrs);
            }
            Ok(_) => errors.push(format!("{host} returned no A/AAAA records")),
            Err(error) => errors.push(format!("{host}: {error:#}")),
        }
    }
    Err(anyhow!(
        "trusted DNS-over-HTTPS resolvers failed: {}",
        errors.join("; ")
    ))
}

async fn resolve_via_doh_endpoint(
    host: &str,
    address: SocketAddr,
    domain: &str,
) -> anyhow::Result<Vec<IpAddr>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(host, address)
        .timeout(Duration::from_secs(3))
        .user_agent(format!("vnt/{}", env!("CARGO_PKG_VERSION")))
        .build()?;
    let domain = domain.trim_end_matches('.');
    let (a, aaaa) = tokio::join!(
        query_doh_record(&client, host, domain, 1),
        query_doh_record(&client, host, domain, 28),
    );
    let mut addrs = Vec::new();
    if let Ok(result) = a {
        addrs.extend(result);
    }
    if let Ok(result) = aaaa {
        addrs.extend(result);
    }
    let (addrs, _) = filter_rfc2544_fake_ips(addrs);
    Ok(addrs)
}

async fn query_doh_record(
    client: &reqwest::Client,
    host: &str,
    domain: &str,
    record_type: u16,
) -> anyhow::Result<Vec<IpAddr>> {
    let url = format!("https://{host}/resolve?name={domain}&type={record_type}");
    let body = client
        .get(url)
        .header("accept", "application/dns-json")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let response: DohResponse = serde_json::from_str(&body)?;
    Ok(response
        .answer
        .unwrap_or_default()
        .into_iter()
        .filter(|answer| answer.record_type == record_type)
        .filter_map(|answer| answer.data.parse::<IpAddr>().ok())
        .collect())
}

/// 校验域名格式：label 非空且不超过 63 字节，全长不超过 253 字节。
/// dns-parser 的 add_question 对非法 label 直接 assert panic，
/// 必须在调用前拦截
fn is_valid_domain(domain: &str) -> bool {
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    !domain.is_empty()
        && domain.len() <= 253
        && domain
            .split('.')
            .all(|label| !label.is_empty() && label.len() <= 63)
}

async fn query<'a>(
    udp: &UdpSocket,
    domain: &str,
    name_server: SocketAddr,
    record_type: QueryType,
    buf: &'a mut [u8],
) -> io::Result<Packet<'a>> {
    if !is_valid_domain(domain) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid domain {domain:?}"),
        ));
    }
    let mut builder = Builder::new_query(1, true);
    builder.add_question(domain, false, record_type, QueryClass::IN);
    // 非法域名（如 label 超长）build 会失败，不能 unwrap panic
    let packet = builder.build().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid domain {domain:?}: {e:?}"),
        )
    })?;

    udp.connect(name_server).await?;
    let mut count = 0;
    let len = loop {
        udp.send(&packet).await?;

        match tokio::time::timeout(Duration::from_secs(3), udp.recv(buf)).await {
            Ok(len) => {
                break len?;
            }
            Err(_) => {
                count += 1;
                if count < 3 {
                    continue;
                }
                Err(io::Error::other(format!("DNS {name_server:?} recv error ")))?
            }
        };
    };

    let pkt = Packet::parse(&buf[..len]).map_err(|e| {
        io::Error::other(format!(
            "domain {domain:?} DNS {name_server:?} data error: {e}"
        ))
    })?;
    if pkt.header.response_code != ResponseCode::NoError {
        return Err(io::Error::other(format!(
            "response_code {} DNS {:?} domain {:?}",
            pkt.header.response_code, name_server, domain
        )));
    }
    if pkt.answers.is_empty() {
        return Err(io::Error::other(format!(
            "No records received DNS {name_server:?} domain {domain:?}"
        )));
    }

    Ok(pkt)
}

pub async fn txt_dns(
    domain: &str,
    name_server: String,
    default_interface: &Option<LocalInterface>,
) -> io::Result<Vec<String>> {
    let name_server: SocketAddr = name_server
        .parse()
        .map_err(|e| io::Error::other(format!("dns {name_server} is error :{e:?}")))?;
    let udp = bind_udp(name_server, default_interface)?;
    let mut buf = vec![0u8; 65536];
    let message = query(&udp, domain, name_server, QueryType::TXT, &mut buf).await?;
    let mut rs = Vec::new();
    for record in message.answers {
        if let RData::TXT(txt) = record.data {
            for x in txt.iter() {
                let txt = std::str::from_utf8(x)
                    .map_err(|_| io::Error::other("record type txt is not string"))?;
                rs.push(txt.to_string());
            }
        }
    }
    Ok(rs)
}

fn bind_udp(
    name_server: SocketAddr,
    default_interface: &Option<LocalInterface>,
) -> io::Result<UdpSocket> {
    let addr: SocketAddr = if name_server.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0; 8], 0))
    };
    let socket = rustp2p_core::socket::bind_udp(addr, default_interface.as_ref())?;
    UdpSocket::from_std(socket.into())
}

pub async fn a_dns(
    domain: String,
    name_server: String,
    default_interface: Option<LocalInterface>,
) -> io::Result<Vec<Ipv4Addr>> {
    let name_server: SocketAddr = name_server
        .parse()
        .map_err(|e| io::Error::other(format!("dns {name_server} is error :{e:?}")))?;
    let udp = bind_udp(name_server, &default_interface)?;
    let mut buf = vec![0u8; 65536];
    let message = query(&udp, &domain, name_server, QueryType::A, &mut buf).await?;
    let mut rs = Vec::new();
    for record in message.answers {
        if let RData::A(a) = record.data {
            rs.push(a.0);
        }
    }
    Ok(rs)
}

pub async fn aaaa_dns(
    domain: String,
    name_server: String,
    default_interface: Option<LocalInterface>,
) -> io::Result<Vec<Ipv6Addr>> {
    let name_server: SocketAddr = name_server
        .parse()
        .map_err(|e| io::Error::other(format!("dns {name_server} is error :{e:?}")))?;
    let udp = bind_udp(name_server, &default_interface)?;
    let mut buf = vec![0u8; 65536];
    let message = query(&udp, &domain, name_server, QueryType::AAAA, &mut buf).await?;
    let mut rs = Vec::new();
    for record in message.answers {
        if let RData::AAAA(a) = record.data {
            rs.push(a.0);
        }
    }
    Ok(rs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非法域名（label 超过 63 字节）必须返回错误而不是 panic
    #[tokio::test]
    async fn test_query_invalid_domain_no_panic() {
        let udp = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        let mut buf = vec![0u8; 512];
        let bad_domain = format!("{}.com", "a".repeat(64));
        let rs = query(
            &udp,
            &bad_domain,
            "127.0.0.1:53".parse().unwrap(),
            QueryType::A,
            &mut buf,
        )
        .await;
        let err = rs.expect_err("invalid domain must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_is_valid_domain() {
        assert!(is_valid_domain("example.com"));
        assert!(is_valid_domain("a-b_1.example.com"));
        assert!(is_valid_domain("example.com.")); // FQDN 尾点合法
        assert!(is_valid_domain(&format!("{}.com", "a".repeat(63))));

        assert!(!is_valid_domain(""));
        assert!(!is_valid_domain(&format!("{}.com", "a".repeat(64))));
        assert!(!is_valid_domain("a..b"));
        assert!(!is_valid_domain(&"a".repeat(254)));
    }

    #[test]
    fn test_filter_rfc2544_fake_ip_ranges() {
        let input = [
            "198.18.0.0".parse().unwrap(),
            "198.19.255.255".parse().unwrap(),
            "2001:2::".parse().unwrap(),
            "2001:2:0:ffff::ffff".parse().unwrap(),
            "198.17.255.255".parse().unwrap(),
            "198.20.0.0".parse().unwrap(),
            "2001:3::".parse().unwrap(),
            "192.0.2.1".parse().unwrap(),
        ];

        let (filtered, fake_count) = filter_rfc2544_fake_ips(input);

        assert_eq!(fake_count, 4);
        assert_eq!(
            filtered,
            vec![
                "198.17.255.255".parse::<IpAddr>().unwrap(),
                "198.20.0.0".parse::<IpAddr>().unwrap(),
                "2001:3::".parse::<IpAddr>().unwrap(),
                "192.0.2.1".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[tokio::test]
    async fn test_dns_query_all_rejects_fake_literal() {
        let error = dns_query_all("198.18.1.109", &Vec::new(), &None)
            .await
            .expect_err("benchmark addresses must not be returned as endpoints");

        assert!(error.to_string().contains("RFC 2544 benchmark"));
    }

    #[test]
    fn test_parse_doh_response() {
        let body = r#"{
            "Status": 0,
            "Answer": [
                {"name":"example.test","type":1,"TTL":60,"data":"198.18.1.109"},
                {"name":"example.test","type":1,"TTL":60,"data":"192.0.2.10"},
                {"name":"example.test","type":5,"TTL":60,"data":"alias.test"}
            ]
        }"#;
        let response: DohResponse = serde_json::from_str(body).unwrap();
        let addrs = response
            .answer
            .unwrap()
            .into_iter()
            .filter(|answer| answer.record_type == 1)
            .filter_map(|answer| answer.data.parse::<IpAddr>().ok())
            .collect::<Vec<_>>();
        let (addrs, fake_count) = filter_rfc2544_fake_ips(addrs);
        assert_eq!(fake_count, 1);
        assert_eq!(addrs, vec!["192.0.2.10".parse::<IpAddr>().unwrap()]);
    }
}
