//! Port mapping the UPnP way (Internet Gateway Device, versions 1 and 2),
//! for routers that do not speak NAT-PMP: the router is searched for on
//! the local network, says in a description where its port mappings are
//! made, and is asked there for one mapping per protocol.
//!
//! The search goes to the whole local network, and whatever answers
//! names an address to fetch and to post to. To keep that from being
//! turned against other hosts, only the default gateway is listened to
//! (any private address where no gateway is known), and every address
//! it names must be its own.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tracing::debug;

/// Where routers are searched for (SSDP).
pub(crate) const SEARCH: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
/// How long answers to the search are waited for.
const SEARCH_WAIT: Duration = Duration::from_secs(3);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
/// A router's description is not read further than this.
const MAX_DESCRIPTION: usize = 256 * 1024;
/// Seconds a mapping is asked for; it is renewed at half of that.
pub(crate) const LIFETIME: u32 = 3600;
/// The services that make port mappings, the preferred first.
const SERVICES: [&str; 3] =
    ["urn:schemas-upnp-org:service:WANIPConnection:2", "urn:schemas-upnp-org:service:WANIPConnection:1", "urn:schemas-upnp-org:service:WANPPPConnection:1"];
/// "Only permanent leases supported": the mapping is asked for again without an end.
const ONLY_PERMANENT: u32 = 725;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("no router answered the search")]
    NoRouter,
    #[error("the router's description is of no use: {0}")]
    Description(&'static str),
    #[error("the router could not be asked: {0}")]
    Http(#[from] reqwest::Error),
    #[error("the router refused with code {0}")]
    Refused(u32),
}

/// A router's service for port mappings, and this host as it sees it.
#[derive(Debug, Clone)]
pub(crate) struct Gateway {
    control: reqwest::Url,
    service: &'static str,
    local: Ipv4Addr,
}

/// A mapping of `port` for TCP and UDP. Dropping it asks the router to
/// end both, without waiting for the answer.
#[derive(Debug)]
pub(crate) struct Mapped {
    gateway: Gateway,
    port: u16,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        let Some(address) = self.gateway.control.socket_addrs(|| Some(80)).ok().and_then(|found| found.first().copied()) else { return };
        for protocol in ["TCP", "UDP"] {
            let (action, body) = delete_request(self.gateway.service, protocol, self.port);
            let Ok(mut stream) = std::net::TcpStream::connect_timeout(&address, Duration::from_millis(500)) else { return };
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            let head = format!(
                "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{}#{action}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                self.gateway.control.path(),
                address,
                self.gateway.service,
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body.as_bytes()));
        }
    }
}

/// Finds the router and has it map `port` to this host for TCP and UDP.
/// `expected` is the default gateway, if known: nothing else is believed.
pub(crate) async fn map_both(port: u16, search: SocketAddr, expected: Option<Ipv4Addr>) -> Result<Mapped, Error> {
    let gateway = discover(search, expected).await?;
    let client = reqwest::Client::builder().timeout(HTTP_TIMEOUT).redirect(reqwest::redirect::Policy::none()).no_proxy().build()?;
    for protocol in ["TCP", "UDP"] {
        match add(&client, &gateway, protocol, port, LIFETIME).await {
            Err(Error::Refused(ONLY_PERMANENT)) => add(&client, &gateway, protocol, port, 0).await?,
            outcome => outcome?,
        }
    }
    debug!(control = %gateway.control, service = gateway.service, "mapped by UPnP");
    Ok(Mapped { gateway, port })
}

/// Searches the local network for a router and reads its description.
async fn discover(search: SocketAddr, expected: Option<Ipv4Addr>) -> Result<Gateway, Error> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let request =
        format!("M-SEARCH * HTTP/1.1\r\nHOST: {SEARCH}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n");
    // Twice, as a datagram may be lost.
    for _ in 0..2 {
        socket.send_to(request.as_bytes(), search).await?;
    }
    let client = reqwest::Client::builder().timeout(HTTP_TIMEOUT).redirect(reqwest::redirect::Policy::none()).no_proxy().build()?;
    let until = tokio::time::Instant::now() + SEARCH_WAIT;
    let mut buffer = vec![0u8; 2048];
    let mut last = Error::NoRouter;
    while let Ok(Ok((length, from))) = tokio::time::timeout_at(until, socket.recv_from(&mut buffer)).await {
        let IpAddr::V4(router) = from.ip() else { continue };
        if !expected.map_or(router.is_private() || router.is_loopback(), |expected| expected == router) {
            continue;
        }
        let answer = String::from_utf8_lossy(&buffer[..length]);
        let Some(location) = header(&answer, "location").and_then(|location| own_address(location, router)) else { continue };
        match describe(&client, location, router).await {
            Ok(gateway) => return Ok(gateway),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// The value of a header in an answer to the search.
fn header<'a>(answer: &'a str, name: &str) -> Option<&'a str> {
    answer.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

/// `address` as a URL, if it is plain HTTP on the router itself.
fn own_address(address: &str, router: Ipv4Addr) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(address).ok()?;
    (url.scheme() == "http" && url.host_str() == Some(router.to_string().as_str())).then_some(url)
}

async fn describe(client: &reqwest::Client, location: reqwest::Url, router: Ipv4Addr) -> Result<Gateway, Error> {
    let mut answer = client.get(location.clone()).send().await?.error_for_status()?;
    let mut description = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        description.extend_from_slice(&chunk);
        if description.len() > MAX_DESCRIPTION {
            return Err(Error::Description("it is too long"));
        }
    }
    let description = String::from_utf8_lossy(&description);
    let (service, control) = control_of(&description).ok_or(Error::Description("it names no service for port mappings"))?;
    // Relative to where the description says, or to where it was found.
    let base = tag(&description, "URLBase").and_then(|base| own_address(base, router)).unwrap_or(location);
    let control = base.join(control).ok().and_then(|url| own_address(url.as_str(), router));
    let control = control.ok_or(Error::Description("its service is at another address"))?;
    // This host as the router reaches it.
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    probe.connect((router, 1900)).await?;
    let IpAddr::V4(local) = probe.local_addr()?.ip() else { return Err(Error::Description("it is not reached over IPv4")) };
    Ok(Gateway { control, service, local })
}

/// The text between `<name>` and `</name>`, the first there is.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let end = xml[start..].find(&format!("</{name}>"))?;
    Some(xml[start..start + end].trim())
}

/// The service for port mappings a description names, and where it is asked.
fn control_of(description: &str) -> Option<(&'static str, &str)> {
    let services: Vec<(&str, &str)> = description
        .split("<service>")
        .skip(1)
        .filter_map(|rest| rest.split_once("</service>"))
        .filter_map(|(service, _)| Some((tag(service, "serviceType")?, tag(service, "controlURL")?)))
        .collect();
    SERVICES.iter().find_map(|wanted| services.iter().find(|(kind, _)| kind == wanted).map(|(_, control)| (*wanted, *control)))
}

fn envelope(service: &str, action: &str, arguments: &[(&str, String)]) -> String {
    let arguments: String = arguments.iter().map(|(name, value)| format!("<{name}>{value}</{name}>")).collect();
    format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{service}\">{arguments}</u:{action}></s:Body></s:Envelope>\r\n"
    )
}

fn delete_request(service: &str, protocol: &str, port: u16) -> (&'static str, String) {
    let arguments = [("NewRemoteHost", String::new()), ("NewExternalPort", port.to_string()), ("NewProtocol", protocol.to_owned())];
    ("DeletePortMapping", envelope(service, "DeletePortMapping", &arguments))
}

/// Asks for the public port `port` to be passed on to the same port here.
async fn add(client: &reqwest::Client, gateway: &Gateway, protocol: &str, port: u16, lifetime: u32) -> Result<(), Error> {
    let arguments = [
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", port.to_string()),
        ("NewProtocol", protocol.to_owned()),
        ("NewInternalPort", port.to_string()),
        ("NewInternalClient", gateway.local.to_string()),
        ("NewEnabled", "1".to_owned()),
        ("NewPortMappingDescription", "Athelion".to_owned()),
        ("NewLeaseDuration", lifetime.to_string()),
    ];
    let request = client
        .post(gateway.control.clone())
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPAction", format!("\"{}#AddPortMapping\"", gateway.service))
        .body(envelope(gateway.service, "AddPortMapping", &arguments));
    let answer = request.send().await?;
    if answer.status().is_success() {
        return Ok(());
    }
    let status = u32::from(answer.status().as_u16());
    let text = answer.text().await.unwrap_or_default();
    Err(Error::Refused(tag(&text, "errorCode").and_then(|code| code.parse().ok()).unwrap_or(status)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const DESCRIPTION: &str = "<?xml version=\"1.0\"?><root><device><deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>\
        <serviceList><service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType><controlURL>/ctl/L3F</controlURL></service></serviceList>\
        <deviceList><device><deviceList><device><serviceList><service>\n<serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\n\
        <controlURL> /ctl/IPConn </controlURL></service></serviceList></device></deviceList></device></deviceList></device></root>";

    #[test]
    fn reads_a_description_and_an_answer_to_the_search() {
        assert_eq!(control_of(DESCRIPTION), Some((SERVICES[1], "/ctl/IPConn")));
        assert_eq!(control_of("<root><service><serviceType>other</serviceType><controlURL>/x</controlURL></service></root>"), None);
        let answer = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLocation: http://192.0.2.1:5000/rootDesc.xml\r\nST: x\r\n\r\n";
        assert_eq!(header(answer, "LOCATION"), Some("http://192.0.2.1:5000/rootDesc.xml"));
        let router = Ipv4Addr::new(192, 0, 2, 1);
        assert!(own_address("http://192.0.2.1:5000/rootDesc.xml", router).is_some());
        // Another host, another scheme: not believed.
        assert!(own_address("http://192.0.2.7/rootDesc.xml", router).is_none());
        assert!(own_address("https://192.0.2.1/rootDesc.xml", router).is_none());
        assert!(own_address("http://192.0.2.1.example/rootDesc.xml", router).is_none());
    }

    /// A router that answers the search, describes itself and notes what
    /// it is asked; it refuses leases with an end if `permanent_only`.
    async fn router(permanent_only: bool) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = http.local_addr().unwrap().port();
        let search = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = search.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1024];
            while let Ok((_, from)) = search.recv_from(&mut buffer).await {
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\nLOCATION: http://127.0.0.1:{port}/rootDesc.xml\r\n\r\n"
                );
                let _ = search.send_to(answer.as_bytes(), from).await;
            }
        });
        let noted = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = http.accept().await {
                let noted = noted.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 4096];
                    // Until the head and the body it announces are there.
                    let text = loop {
                        let Ok(read) = stream.read(&mut buffer).await else { return };
                        request.extend_from_slice(&buffer[..read]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = header(head, "content-length").and_then(|length| length.parse::<usize>().ok()).unwrap_or(0);
                            if body.len() >= length {
                                break text;
                            }
                        }
                        if read == 0 {
                            return;
                        }
                    };
                    let answer = if text.starts_with("GET /rootDesc.xml") {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{DESCRIPTION}", DESCRIPTION.len())
                    } else {
                        let action = if text.contains("#AddPortMapping") { "add" } else { "delete" };
                        let lease = tag(&text, "NewLeaseDuration").unwrap_or("-");
                        noted.lock().unwrap().push(format!(
                            "{action} {} {} to {}:{} lease {lease}",
                            tag(&text, "NewProtocol").unwrap(),
                            tag(&text, "NewExternalPort").unwrap(),
                            tag(&text, "NewInternalClient").unwrap_or("-"),
                            tag(&text, "NewInternalPort").unwrap_or("-")
                        ));
                        if permanent_only && lease != "0" && action == "add" {
                            let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>725</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
                            format!("HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{fault}", fault.len())
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                        }
                    };
                    let _ = stream.write_all(answer.as_bytes()).await;
                });
            }
        });
        (address, asked)
    }

    #[tokio::test]
    async fn maps_both_protocols_and_withdraws_them() {
        let (search, asked) = router(false).await;
        let mapped = map_both(6881, search, None).await.unwrap();
        assert_eq!(*asked.lock().unwrap(), ["add TCP 6881 to 127.0.0.1:6881 lease 3600", "add UDP 6881 to 127.0.0.1:6881 lease 3600"]);
        asked.lock().unwrap().clear();
        tokio::task::spawn_blocking(move || drop(mapped)).await.unwrap();
        for _ in 0..50 {
            if asked.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*asked.lock().unwrap(), ["delete TCP 6881 to -:- lease -", "delete UDP 6881 to -:- lease -"]);

        // A router that knows no leases with an end is asked for one without.
        let (search, asked) = router(true).await;
        std::mem::forget(map_both(6881, search, None).await.unwrap());
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 4);
            assert!(asked[0].ends_with("lease 3600") && asked[1].ends_with("lease 0") && asked[3].starts_with("add UDP") && asked[3].ends_with("lease 0"));
        }

        // Only the gateway is believed, where one is known.
        let (search, _) = router(false).await;
        assert!(matches!(map_both(6881, search, Some(Ipv4Addr::new(192, 0, 2, 1))).await, Err(Error::NoRouter)));
    }
}
