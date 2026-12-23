//! 모든 HTTP 요청이 지나는 곳. 클라이언트 공통 설정과 접속할 수 있는 주소를 정한다.
//!
//! `Options::public_addresses_only` 를 켜면 사내망이나 이 서버 자신에 접속하지 못하게, 실제로
//! 연결할 IP 를 연결 직전에 검사한다. 이름만 검사하면 공개 도메인이 내부 IP 를 가리키거나
//! (DNS rebinding) 외부 페이지가 내부 주소로 넘기는 경우를 막지 못한다.

use std::error::Error;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, RequestBuilder, Response};
use url::{Host, Url};

const MAX_REDIRECTS: usize = 10;

tokio::task_local! {
    /// 이번 점검의 `Options::public_addresses_only`.
    pub static PUBLIC_ONLY: bool;
}

/// 점검 밖에서 부르면 막는 쪽으로 동작한다. 단위 테스트만 로컬 서버에 접속할 수 있다.
fn public_only() -> bool {
    PUBLIC_ONLY.try_with(|on| *on).unwrap_or(!cfg!(test))
}

/// 공개 인터넷 주소가 아니라서 접속하지 않음.
#[derive(Debug)]
struct NotPublic;

impl fmt::Display for NotPublic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a public address")
    }
}

impl Error for NotPublic {}

/// 요청이 실패한 이유.
#[derive(Debug)]
pub enum RequestError {
    /// 공개 인터넷 주소가 아니라서 접속하지 않음
    NotPublic,
    Http(reqwest::Error),
}

impl From<reqwest::Error> for RequestError {
    fn from(error: reqwest::Error) -> Self {
        let mut source: Option<&(dyn Error + 'static)> = error.source();
        while let Some(e) = source {
            if e.is::<NotPublic>() {
                return Self::NotPublic;
            }
            source = e.source();
        }
        Self::Http(error)
    }
}

/// 인터넷에서 접근할 수 있는 IP 인지. 사설·루프백·링크 로컬(클라우드 메타데이터 포함)·문서용·
/// 예약 대역과, IPv4 를 감싼 IPv6 전환 주소를 막는다.
fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 168, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            )
        }
        IpAddr::V6(ip) => {
            // 전역 유니캐스트(2000::/3)만 허용하고 그 안의 특수 대역을 뺀다
            matches!(ip.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x01ff | 0x0db8, ..] | [0x2002, ..] | [0x3fff, 0..=0x0fff, ..]
                )
        }
    }
}

/// 주소에 적힌 그대로 볼 때 공개 웹 주소인지. 이름이 가리키는 IP 는 [`PublicResolver`]가 검사한다.
fn is_public_url(url: &Url) -> bool {
    let host = match url.host() {
        Some(Host::Ipv4(ip)) => is_public_ip(ip.into()),
        Some(Host::Ipv6(ip)) => is_public_ip(ip.into()),
        Some(Host::Domain(_)) => true,
        None => false,
    };
    host && matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.port_or_known_default(), Some(80 | 443))
}

struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let addresses: Vec<SocketAddr> = found.collect();
            // 공개 IP 와 내부 IP 를 섞어 돌려주는 이름도 막는다
            if addresses.iter().all(|a| is_public_ip(a.ip())) {
                Ok(Box::new(addresses.into_iter()) as Addrs)
            } else {
                Err(NotPublic.into())
            }
        })
    }
}

/// 모든 클라이언트의 공통 설정.
///
/// 연결을 재사용하지 않는다. 응답 뒤에 말없이 연결을 끊는 서버가 있어, 재사용하면 멀쩡한
/// 페이지도 가끔 요청에 실패하고 점검할 때마다 결과가 달라진다.
pub fn client_builder(user_agent: &str, timeout: Duration) -> ClientBuilder {
    let builder = Client::builder()
        .user_agent(user_agent)
        .timeout(timeout)
        .pool_max_idle_per_host(0);
    if !public_only() {
        return builder.redirect(Policy::limited(MAX_REDIRECTS));
    }
    // 프록시를 거치면 검사한 IP 와 실제 연결이 달라지므로 환경 변수의 프록시도 쓰지 않는다
    builder
        .no_proxy()
        .dns_resolver(Arc::new(PublicResolver))
        .redirect(Policy::custom(|attempt| {
            match check_hop(attempt.previous().len(), attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(reason) => attempt.error(reason),
            }
        }))
}

/// 리다이렉트를 따라가도 되는지.
fn check_hop(previous: usize, url: &Url) -> Result<(), Box<dyn Error + Send + Sync>> {
    if previous > MAX_REDIRECTS {
        Err("too many redirects".into())
    } else if is_public_url(url) {
        Ok(())
    } else {
        Err(NotPublic.into())
    }
}

/// 요청을 보낸다. IP 를 그대로 적은 주소는 이름 조회를 거치지 않으므로 여기서 검사한다.
pub async fn execute(request: RequestBuilder) -> Result<Response, RequestError> {
    let (client, request) = request.build_split();
    let request = request?;
    if public_only() && !is_public_url(request.url()) {
        return Err(RequestError::NotPublic);
    }
    Ok(client.execute(request).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn separates_public_addresses() {
        for ip in [
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "100.63.0.1",
            "2606:4700:4700::1111",
            "2404:6800:4004::200e",
        ] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.18.0.2",
            "192.168.0.26",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:192.168.0.8",
            "::ffff:8.8.8.8",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001:db8::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn checks_the_address_as_written() {
        for (url, public) in [
            ("https://example.com/path", true),
            ("http://example.com", true),
            ("https://8.8.8.8/", true),
            ("https://[2606:4700:4700::1111]/", true),
            ("https://example.com:8443/", false),
            ("http://example.com:5432/", false),
            ("https://user:secret@example.com/", false),
            ("https://:secret@example.com/", false),
            ("http://127.0.0.1/", false),
            ("http://2130706433/", false),
            ("http://0x7f.1/", false),
            ("http://[::1]/", false),
            ("ftp://example.com/", false),
            ("data:text/plain,x", false),
        ] {
            assert_eq!(is_public_url(&Url::parse(url).unwrap()), public, "{url}");
        }
    }

    async fn guarded(url: &str) -> Result<Response, RequestError> {
        PUBLIC_ONLY
            .scope(true, async {
                let client = client_builder("t", Duration::from_secs(5)).build().unwrap();
                execute(client.get(url)).await
            })
            .await
    }

    #[tokio::test]
    async fn internal_addresses_are_blocked_before_connecting() {
        for url in ["http://127.0.0.1/", "http://localhost/"] {
            assert!(
                matches!(guarded(url).await, Err(RequestError::NotPublic)),
                "{url}"
            );
        }
        // 막은 것과 다른 이유로 실패한 것을 구분한다
        for url in ["not a url", "http://no-such-host.invalid/"] {
            assert!(matches!(guarded(url).await, Err(RequestError::Http(_))));
        }
    }

    #[tokio::test]
    async fn names_are_allowed_only_when_every_address_is_public() {
        let resolve = |name: &str| PublicResolver.resolve(name.parse().unwrap());
        assert_eq!(resolve("8.8.8.8").await.unwrap().count(), 1);
        let error = resolve("localhost").await.err().unwrap();
        assert_eq!(error.to_string(), "not a public address");
    }

    #[tokio::test]
    async fn redirects_to_internal_addresses_are_not_followed() {
        // 첫 주소 검사를 건너뛰고 클라이언트의 리다이렉트 규칙만 본다
        let client = PUBLIC_ONLY.sync_scope(true, || {
            client_builder("t", Duration::from_secs(5)).build().unwrap()
        });
        for (location, blocked) in [("/next", true), ("http://no-such-host.invalid/", false)] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(302).insert_header("location", location))
                .expect(1)
                .mount(&server)
                .await;
            let error = client.get(server.uri()).send().await.unwrap_err();
            assert_eq!(
                matches!(error.into(), RequestError::NotPublic),
                blocked,
                "{location}"
            );
        }
        let public = Url::parse("https://example.com/").unwrap();
        assert!(check_hop(MAX_REDIRECTS, &public).is_ok());
        assert!(check_hop(MAX_REDIRECTS + 1, &public).is_err());
    }
}
