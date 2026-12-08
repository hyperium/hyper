// Test: an upgraded HTTP/2 stream must not keep a received DATA frame's
// memory once its bytes have been read.
//
// A DATA payload is a slice of the h2 connection's read buffer. When an
// upgraded stream has copied all of a payload out, the empty slice left
// behind still holds that whole buffer allocation, until the stream receives
// its next frame. An idle stream (a WebSocket or tunnel waiting for its peer)
// then keeps a read buffer's worth of memory each.
//
// The test opens many upgraded streams on one connection, sends each one
// DATA frame, and lets the server read every byte while keeping the streams
// open. A counting allocator then shows how much memory the read frames still
// hold.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::Empty;
use hyper::body::Incoming as IncomingBody;
use hyper::server::conn::http2;
use hyper::service::service_fn;
use support::{TokioExecutor, TokioIo};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

mod support;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            LIVE.fetch_add(layout.size() as isize, Ordering::SeqCst);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        LIVE.fetch_sub(layout.size() as isize, Ordering::SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = System.realloc(ptr, layout, new_size);
        if !p.is_null() {
            LIVE.fetch_add(new_size as isize - layout.size() as isize, Ordering::SeqCst);
        }
        p
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const STREAMS: usize = 32;
const FRAME: usize = 16 * 1024 - 64;

#[tokio::test(flavor = "current_thread")]
async fn h2_upgraded_read_releases_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Each upgraded stream reports once it is upgraded and once it has read
    // its frame, then stays open until the test ends.
    let (upgraded_tx, mut upgraded_rx) = mpsc::unbounded_channel::<()>();
    let (read_tx, mut read_rx) = mpsc::unbounded_channel::<()>();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    let svc = service_fn(move |req: Request<IncomingBody>| {
        let on_upgrade = hyper::upgrade::on(req);
        let upgraded_tx = upgraded_tx.clone();
        let read_tx = read_tx.clone();
        let mut stop_rx = stop_rx.clone();
        tokio::spawn(async move {
            let mut upgraded = TokioIo::new(on_upgrade.await.expect("on_upgrade"));
            upgraded_tx.send(()).unwrap();
            // A small buffer in the task itself: reading allocates nothing,
            // so the test sees only what the stream keeps.
            let mut buf = [0u8; 1024];
            let mut left = FRAME;
            while left > 0 {
                let n = upgraded.read(&mut buf[..left.min(1024)]).await.unwrap();
                assert!(n > 0, "stream ended early");
                left -= n;
            }
            read_tx.send(()).unwrap();
            let _ = stop_rx.wait_for(|stop| *stop).await;
            drop(upgraded);
        });
        futures_util::future::ok::<_, hyper::Error>(
            Response::builder()
                .status(200)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
    });

    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let _ = http2::Builder::new(TokioExecutor)
            .serve_connection(TokioIo::new(socket), svc)
            .await;
    });

    let conn = TcpStream::connect(addr).await.unwrap();
    let (h2, connection) = h2::client::handshake(conn).await.unwrap();
    let (conn_done_tx, conn_done_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = connection.await;
        let _ = conn_done_tx.send(());
    });
    let mut h2 = h2.ready().await.unwrap();

    let mut streams = Vec::new();
    for _ in 0..STREAMS {
        let request = Request::connect("localhost").body(()).unwrap();
        let (response, send_stream) = h2.send_request(request, false).unwrap();
        let response = response.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        streams.push((response.into_body(), send_stream));
        h2 = h2.ready().await.unwrap();
    }
    for _ in 0..STREAMS {
        upgraded_rx.recv().await.unwrap();
    }

    // One frame at a time: each arrives after the previous one was read, so
    // the connection reads it into new buffer memory.
    let before = LIVE.load(Ordering::SeqCst);
    for (_, send_stream) in streams.iter_mut() {
        send_stream
            .send_data(Bytes::from(vec![7u8; FRAME]), false)
            .unwrap();
        read_rx.recv().await.unwrap();
    }
    let after = LIVE.load(Ordering::SeqCst);

    // Everything sent has been read. What the streams still hold must not
    // grow with the number of frames read: well under one frame per stream.
    let held = after - before;
    assert!(
        held < (STREAMS * FRAME / 4) as isize,
        "{} upgraded streams hold {} bytes after reading their frames",
        STREAMS,
        held
    );

    stop_tx.send(true).unwrap();
    drop(streams);
    drop(h2);
    let _ = conn_done_rx.await;
}
