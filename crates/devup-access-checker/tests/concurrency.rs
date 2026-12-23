//! `Options::per_host_concurrency` 가 실제로 보내는 요청에 적용되는지 본다.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use devup_access_checker::{Checker, Options, Presence};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 처리 중인 요청 수의 최댓값을 기록하는 서버.
async fn serve() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (active, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let seen = peak.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (active, peak) = (active.clone(), peak.clone());
            tokio::spawn(async move {
                let mut request = [0u8; 4096];
                // 요청을 보내지 않고 닫는 예비 연결은 세지 않는다
                if socket.read(&mut request).await.unwrap_or(0) == 0 {
                    return;
                }
                peak.fetch_max(active.fetch_add(1, SeqCst) + 1, SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                active.fetch_sub(1, SeqCst);
                let body =
                    "<!doctype html><html><head><title>제목</title></head><body>본문</body></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all((head + body).as_bytes()).await;
            });
        }
    });
    (origin, seen)
}

async fn peak_with(concurrency: Option<usize>) -> usize {
    let (origin, peak) = serve().await;
    let mut options = Options::default();
    if let Some(n) = concurrency {
        options.per_host_concurrency = n;
    }
    let report = Checker::new(options).check(&origin).await.unwrap();
    assert_eq!(
        report.get("meta.title").unwrap().presence,
        Presence::Present
    );
    peak.load(SeqCst)
}

#[tokio::test]
async fn sends_no_more_requests_at_once_than_allowed() {
    assert_eq!(peak_with(Some(1)).await, 1);
    assert_eq!(peak_with(Some(3)).await, 3);
    let default = peak_with(None).await;
    assert!((4..=8).contains(&default), "{default}");
}
