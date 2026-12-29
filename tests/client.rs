#![deny(warnings)]
#![warn(rust_2018_idioms)]

use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::pin::Pin;
use std::thread;
use std::time::Duration;

use http::uri::PathAndQuery;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, StatusCode, Uri, Version};

use bytes::Bytes;
use futures_channel::oneshot;
use futures_util::future::{self, FutureExt, TryFuture, TryFutureExt};
use support::TokioIo;
use tokio::net::TcpStream;
mod support;

fn s(buf: &[u8]) -> &str {
    std::str::from_utf8(buf).expect("from_utf8")
}

async fn concat<B>(b: B) -> Result<Bytes, B::Error>
where
    B: hyper::body::Body,
{
    b.collect().await.map(|c| c.to_bytes())
}

async fn concat_with_trailers<B>(b: B) -> Result<(Bytes, Option<HeaderMap>), B::Error>
where
    B: hyper::body::Body,
{
    let collect = b.collect().await?;
    let trailers = collect.trailers().cloned();
    let bytes = collect.to_bytes();

    Ok((bytes, trailers))
}

async fn tcp_connect(addr: &SocketAddr) -> std::io::Result<TokioIo<TcpStream>> {
    TcpStream::connect(*addr).await.map(TokioIo::new)
}

#[derive(Clone)]
struct HttpInfo {
    remote_addr: SocketAddr,
}

#[derive(Debug)]
enum Error {
    Io(std::io::Error),
    Hyper(hyper::Error),
    AbsoluteUriRequired,
    UnsupportedVersion,
}

impl Error {
    fn is_incomplete_message(&self) -> bool {
        match self {
            Self::Hyper(err) => err.is_incomplete_message(),
            _ => false,
        }
    }

    fn is_parse(&self) -> bool {
        match self {
            Self::Hyper(err) => err.is_parse(),
            _ => false,
        }
    }

    fn is_parse_too_large(&self) -> bool {
        match self {
            Self::Hyper(err) => err.is_parse_too_large(),
            _ => false,
        }
    }

    fn is_parse_status(&self) -> bool {
        match self {
            Self::Hyper(err) => err.is_parse_status(),
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(fmt),
            Self::Hyper(err) => err.fmt(fmt),
            Self::AbsoluteUriRequired => write!(fmt, "client requires absolute-form URIs"),
            Self::UnsupportedVersion => write!(fmt, "request has unsupported HTTP version"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<hyper::Error> for Error {
    fn from(err: hyper::Error) -> Self {
        Self::Hyper(err)
    }
}

macro_rules! test {
    (
        name: $name:ident,
        server:
            expected: $server_expected:expr,
            reply: $server_reply:expr,
        client:
            $(options: {$(
                $c_opt_prop:ident: $c_opt_val:tt,
            )*},)?
            request: {$(
                $c_req_prop:ident: $c_req_val:tt,
            )*},

            response:
                status: $client_status:ident,
                headers: { $($response_header_name:expr => $response_header_val:expr,)* },
                body: $response_body:expr,
                $(trailers: {$(
                    $response_trailer_name:expr => $response_trailer_val:expr,
                )*},)?
    ) => (
        #[test]
        fn $name() {
            let _ = pretty_env_logger::try_init();
            let rt = support::runtime();

            let res = test! {
                INNER;
                name: $name,
                runtime: &rt,
                server:
                    expected: $server_expected,
                    reply: $server_reply,
                client:
                    $(options: {$(
                        $c_opt_prop: $c_opt_val,
                    )*},)?
                    request: {$(
                        $c_req_prop: $c_req_val,
                    )*},
            }.expect("test");


            assert_eq!(res.status(), StatusCode::$client_status);
            $(
                assert_eq!(
                    res
                        .headers()
                        .get($response_header_name)
                        .expect(concat!("response header '", stringify!($response_header_name), "'")),
                    $response_header_val,
                    "response header '{}'",
                    stringify!($response_header_name),
                );
            )*

            let (body, _trailers) = rt.block_on(concat_with_trailers(res))
                .expect("body concat wait");

            let expected_res_body = Option::<&[u8]>::from($response_body)
                .unwrap_or_default();
            assert_eq!(body.as_ref(), expected_res_body);

            $($(
                assert_eq!(
                    _trailers.as_ref().expect("trailers is None")
                        .get($response_trailer_name)
                        .expect(concat!("trailer header '", stringify!($response_trailer_name), "'")),
                    $response_trailer_val,
                    "trailer '{}'",
                    stringify!($response_trailer_name),
                );
            )*)?
        }
    );
    (
        name: $name:ident,
        server:
            expected: $server_expected:expr,
            reply: $server_reply:expr,
        client:
            request: {$(
                $c_req_prop:ident: $c_req_val:tt,
            )*},

            error: $err:expr,
    ) => (
        #[test]
        fn $name() {
            let _ = pretty_env_logger::try_init();
            let rt = support::runtime();

            let err: Error = test! {
                INNER;
                name: $name,
                runtime: &rt,
                server:
                    expected: $server_expected,
                    reply: $server_reply,
                client:
                    request: {$(
                        $c_req_prop: $c_req_val,
                    )*},
            }.unwrap_err();

            fn infer_closure<F: FnOnce(&Error) -> bool>(f: F) -> F { f }

            let closure = infer_closure($err);
            if !closure(&err) {
                panic!("expected error, unexpected variant: {:?}", err);
            }
        }
    );

    (
        INNER;
        name: $name:ident,
        runtime: $runtime:expr,
        server:
            expected: $server_expected:expr,
            reply: $server_reply:expr,
        client:
            $(options: {$(
                $c_opt_prop:ident: $c_opt_val:tt,
            )*},)?
            request: {$(
                $c_req_prop:ident: $c_req_val:tt,
            )*},
    ) => ({
        let server = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = server.local_addr().expect("local_addr");
        let rt = $runtime;

        #[allow(unused_assignments, unused_mut)]
        let mut body = BodyExt::boxed(http_body_util::Empty::<bytes::Bytes>::new());
        let mut req_builder = Request::builder();
        $(
            test!(@client_request; req_builder, body, addr, $c_req_prop: $c_req_val);
        )*
        let mut req = req_builder
            .body(body)
            .expect("request builder");

        let res = async move {
            // Wrapper around hyper::client::conn::Builder with set_host field to mimic
            // hyper::client::Builder.
            struct Builder {
                inner: hyper::client::conn::http1::Builder,
                set_host: bool,
                http09_responses: bool,
            }

            impl Builder {
                fn new() -> Self {
                    Self {
                        inner: hyper::client::conn::http1::Builder::new(),
                        set_host: true,
                        http09_responses: false,
                    }
                }

                #[allow(unused)]
                fn set_host(&mut self, val: bool) -> &mut Self {
                    self.set_host = val;
                    self
                }

                #[allow(unused)]
                fn http09_responses(&mut self, val: bool) -> &mut Self {
                    self.http09_responses = val;
                    self.inner.http09_responses(val);
                    self
                }
            }

            impl std::ops::Deref for Builder {
                type Target = hyper::client::conn::http1::Builder;

                fn deref(&self) -> &Self::Target {
                    &self.inner
                }
            }

            impl std::ops::DerefMut for Builder {
                fn deref_mut(&mut self) -> &mut Self::Target {
                    &mut self.inner
                }
            }

            #[allow(unused_mut)]
            let mut builder = Builder::new();
            $(builder$(.$c_opt_prop($c_opt_val))*;)?


            if req.version() == Version::HTTP_09 && !builder.http09_responses {
                return Err(Error::UnsupportedVersion);
            }

            if req.version() == Version::HTTP_2 {
                return Err(Error::UnsupportedVersion);
            }

            let host = req.uri().host().ok_or(Error::AbsoluteUriRequired)?;
            let port = req.uri().port_u16().unwrap_or(80);

            let stream = TcpStream::connect(format!("{}:{}", host, port)).await?;

            let extra = HttpInfo {
                remote_addr: stream.peer_addr().unwrap(),
            };

            if builder.set_host {
                let host = req.uri().host().expect("no host in uri");
                let port = req.uri().port_u16().expect("no port in uri");

                let host = format!("{}:{}", host, port);

                req.headers_mut().append("Host", HeaderValue::from_str(&host).unwrap());
            }

            let (mut sender, conn) = builder.handshake(TokioIo::new(stream)).await?;

            tokio::task::spawn(async move {
                if let Err(err) = conn.await {
                    panic!("{}", err);
                }
            });

            let mut builder = Uri::builder();
            if req.method() == Method::CONNECT {
                builder = builder.authority(format!("{}:{}", req.uri().host().unwrap(), req.uri().port_u16().unwrap()));
            } else {
                builder = builder.path_and_query(req.uri().path_and_query().cloned().unwrap_or(PathAndQuery::from_static("/")));
            }
            *req.uri_mut() = builder.build().unwrap();

            let mut resp = sender.send_request(req).await?;

            resp.extensions_mut().insert(extra);
            Ok(resp)
        };

        let (tx, rx) = oneshot::channel();

        let thread = thread::Builder::new()
            .name(format!("tcp-server<{}>", stringify!($name)));
        thread.spawn(move || {
            let mut inc = server.accept().expect("accept").0;
            inc.set_read_timeout(Some(Duration::from_secs(5))).expect("set_read_timeout");
            inc.set_write_timeout(Some(Duration::from_secs(5))).expect("set_write_timeout");
            let expected = format!($server_expected, addr=addr);
            let mut buf = [0; 4096];
            let mut n = 0;
            while n < buf.len() && n < expected.len() {
                n += match inc.read(&mut buf[n..]) {
                    Ok(n) => n,
                    Err(e) => panic!("failed to read request, partially read = {:?}, error: {}", s(&buf[..n]), e),
                };
            }
            assert_eq!(s(&buf[..n]), expected);

            inc.write_all($server_reply.as_ref()).expect("write_all");
            let _ = tx.send(Ok::<_, Error>(()));
        }).expect("thread spawn");

        let rx = rx.expect("thread panicked");

        rt.block_on(future::try_join(res, rx).map_ok(|r| r.0)).map(move |mut resp| {
            // Always check that HttpConnector has set the "extra" info...
            let extra = resp
                .extensions_mut()
                .remove::<HttpInfo>()
                .expect("HttpConnector should set HttpInfo");

            assert_eq!(extra.remote_addr, addr, "HttpInfo should have server addr");

            resp
        })
    });

    (
        @client_request;
        $req_builder:ident,
        $body:ident,
        $addr:ident,
        $c_req_prop:ident: $c_req_val:tt
    ) => ({
        __client_req_prop!($req_builder, $body, $addr, $c_req_prop: $c_req_val)
    });
}

macro_rules! __client_req_prop {
    ($req_builder:ident, $body:ident, $addr:ident, headers: $map:tt) => {{
        __client_req_header!($req_builder, $map)
    }};

    ($req_builder:ident, $body:ident, $addr:ident, method: $method:ident) => {{
        $req_builder = $req_builder.method(Method::$method);
    }};

    ($req_builder:ident, $body:ident, $addr:ident, version: $version:ident) => {{
        $req_builder = $req_builder.version(hyper::Version::$version);
    }};

    ($req_builder:ident, $body:ident, $addr:ident, url: $url:expr) => {{
        $req_builder = $req_builder.uri(format!($url, addr = $addr));
    }};

    ($req_builder:ident, $body:ident, $addr:ident, body: $body_e:expr) => {{
        $body = BodyExt::boxed(http_body_util::Full::from($body_e));
    }};

    ($req_builder:ident, $body:ident, $addr:ident, body_stream: $body_e:expr) => {{
        $body = BodyExt::boxed(StreamBody::new(futures_util::TryStreamExt::map_ok(
            $body_e,
            Frame::data,
        )));
    }};

    ($req_builder:ident, $body:ident, $addr:ident, body_stream_with_trailers: $body_e:expr) => {{
        use support::trailers::StreamBodyWithTrailers;
        let (body, trailers) = $body_e;
        $body = BodyExt::boxed(StreamBodyWithTrailers::with_trailers(
            futures_util::TryStreamExt::map_ok(body, Frame::data),
            trailers,
        ));
    }};
}

macro_rules! __client_req_header {
    ($req_builder:ident, { $($name:expr => $val:expr,)* }) => {{
        $(
        $req_builder = $req_builder.header($name, $val);
        )*
    }}
}

static REPLY_OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";

test! {
    name: client_get,

    server:
        expected: "GET / HTTP/1.1\r\nhost: {addr}\r\n\r\n",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
        },
        response:
            status: OK,
            headers: {
                "Content-Length" => "0",
            },
            body: None,
}

test! {
    name: client_get_query,

    server:
        expected: "GET /foo?key=val HTTP/1.1\r\nhost: {addr}\r\n\r\n",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/foo?key=val#dont_send_me",
        },
        response:
            status: OK,
            headers: {
                "Content-Length" => "0",
            },
            body: None,
}

test! {
    name: client_get_req_body_implicitly_empty,

    server:
        expected: "GET / HTTP/1.1\r\nhost: {addr}\r\n\r\n",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            body: "", // not Body::empty
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_get_req_body_chunked,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            transfer-encoding: chunked\r\n\
            host: {addr}\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "transfer-encoding" => "chunked",
            },
            body: "hello", // not Body::empty
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_transfer_encoding_repair,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            transfer-encoding: foo, chunked\r\n\
            host: {addr}\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "transfer-encoding" => "foo",
            },
            body: "hello", // not Body::empty
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_get_req_body_chunked_http10,

    server:
        expected: "\
            GET / HTTP/1.0\r\n\
            host: {addr}\r\n\
            content-length: 5\r\n\
            \r\n\
            hello\
            ",
        reply: "HTTP/1.0 200 OK\r\ncontent-length: 0\r\n\r\n",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "transfer-encoding" => "chunked",
            },
            version: HTTP_10,
            body: "hello",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_get_req_body_chunked_with_trailer,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            Trailer: value\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
        },
        response:
            status: OK,
            headers: {},
            body: &b"hello"[..],
}

test! {
    name: client_get_req_body_chunked_with_multiple_trailers,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            Trailer: value\r\n\
            another-trainer: another-value\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
        },
        response:
            status: OK,
            headers: {},
            body: &b"hello"[..],
}

test! {
    name: client_post_req_body_chunked_with_trailer,

    server:
        expected: "\
            POST / HTTP/1.1\r\n\
            trailer: chunky-trailer\r\n\
            host: {addr}\r\n\
            transfer-encoding: chunked\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            chunky-trailer: header data\r\n\
            \r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: POST,
            url: "http://{addr}/",
            headers: {
                "trailer" => "chunky-trailer",
            },
            body_stream_with_trailers: (
                (futures_util::stream::once(async { Ok::<_, Infallible>(Bytes::from("hello"))})),
                HeaderMap::from_iter(vec![(
                    HeaderName::from_static("chunky-trailer"),
                    HeaderValue::from_static("header data")
                )].into_iter())),
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_post_req_body_chunked_with_trailer_titlecase,

    server:
        expected: "\
            POST / HTTP/1.1\r\n\
            trailer: Chunky-Trailer\r\n\
            host: {addr}\r\n\
            transfer-encoding: chunked\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            chunky-trailer: header data\r\n\
            \r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: POST,
            url: "http://{addr}/",
            headers: {
                "trailer" => "Chunky-Trailer",
            },
            body_stream_with_trailers: (
                (futures_util::stream::once(async { Ok::<_, Infallible>(Bytes::from("hello"))})),
                HeaderMap::from_iter(vec![(
                    HeaderName::from_static("chunky-trailer"),
                    HeaderValue::from_static("header data")
                )].into_iter())),
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_res_body_chunked_with_trailer,

    server:
        expected: "GET / HTTP/1.1\r\nte: trailers\r\nhost: {addr}\r\n\r\n",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            transfer-encoding: chunked\r\n\
            trailer: chunky-trailer\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            chunky-trailer: header data\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "te" => "trailers",
            },
        },
        response:
            status: OK,
            headers: {
                "Transfer-Encoding" => "chunked",
            },
            body: &b"hello"[..],
            trailers: {
                "chunky-trailer" => "header data",
            },
}

test! {
    name: client_res_body_chunked_with_trailer_titlecase,

    server:
        expected: "GET / HTTP/1.1\r\nte: trailers\r\nhost: {addr}\r\n\r\n",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            transfer-encoding: chunked\r\n\
            trailer: Chunky-Trailer\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            chunky-trailer: header data\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "te" => "trailers",
            },
        },
        response:
            status: OK,
            headers: {
                "Transfer-Encoding" => "chunked",
            },
            body: &b"hello"[..],
            trailers: {
                "chunky-trailer" => "header data",
            },
}

test! {
    name: client_res_body_chunked_with_pathological_trailers,

    server:
        expected: "GET / HTTP/1.1\r\nte: trailers\r\nhost: {addr}\r\n\r\n",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            transfer-encoding: chunked\r\n\
            trailer: chunky-trailer1, chunky-trailer2, chunky-trailer3, chunky-trailer4, chunky-trailer5\r\n\
            \r\n\
            5\r\n\
            hello\r\n\
            0\r\n\
            chunky-trailer1: header data1\r\n\
            chunky-trailer2: header data2\r\n\
            chunky-trailer3: header data3\r\n\
            chunky-trailer4: header data4\r\n\
            chunky-trailer5: header data5\r\n\
            sneaky-trailer: not in trailer header\r\n\
            transfer-encoding: chunked\r\n\
            content-length: 5\r\n\
            trailer: foo\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "te" => "trailers",
            },
        },
        response:
            status: OK,
            headers: {
                "Transfer-Encoding" => "chunked",
            },
            body: &b"hello"[..],
            trailers: {
                "chunky-trailer1" => "header data1",
                "chunky-trailer2" => "header data2",
                "chunky-trailer3" => "header data3",
                "chunky-trailer4" => "header data4",
                "chunky-trailer5" => "header data5",
                "sneaky-trailer" => "not in trailer header",
                "transfer-encoding" => "chunked",
                "content-length" => "5",
                "trailer" => "foo",
            },
}

test! {
    name: client_get_req_body_sized,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            content-length: 5\r\n\
            host: {addr}\r\n\
            \r\n\
            hello\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "Content-Length" => "5",
            },
            // use a "stream" (where Body doesn't know length) with a
            // content-length header
            body_stream: (futures_util::stream::once(async {
                Ok::<_, Infallible>(Bytes::from("hello"))
            })),
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_get_req_body_unknown,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            // steam means we don't know the content-length,
            // but we're wrapping a non-empty stream.
            //
            // But since the headers cannot tell us, and the method typically
            // doesn't have a body, the body must be ignored.
            body_stream: (futures_util::stream::once(async {
                Ok::<_, Infallible>(Bytes::from("hello"))
            })),
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_get_req_body_unknown_http10,

    server:
        expected: "\
            GET / HTTP/1.0\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "HTTP/1.0 200 OK\r\ncontent-length: 0\r\n\r\n",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "transfer-encoding" => "chunked",
            },
            version: HTTP_10,
            // steam means we don't know the content-length,
            // but we're wrapping a non-empty stream.
            //
            // But since the headers cannot tell us, the body must be ignored.
            body_stream: (futures_util::stream::once(async {
                Ok::<_, Infallible>(Bytes::from("hello"))
            })),
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_post_sized,

    server:
        expected: "\
            POST /length HTTP/1.1\r\n\
            content-length: 7\r\n\
            host: {addr}\r\n\
            \r\n\
            foo bar\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: POST,
            url: "http://{addr}/length",
            headers: {
                "Content-Length" => "7",
            },
            body: "foo bar",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_post_chunked,

    server:
        expected: "\
            POST /chunks HTTP/1.1\r\n\
            transfer-encoding: chunked\r\n\
            host: {addr}\r\n\
            \r\n\
            B\r\n\
            foo bar baz\r\n\
            0\r\n\r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: POST,
            url: "http://{addr}/chunks",
            headers: {
                "Transfer-Encoding" => "chunked",
            },
            body: "foo bar baz",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_post_unknown,

    server:
        expected: "\
            POST /chunks HTTP/1.1\r\n\
            host: {addr}\r\n\
            transfer-encoding: chunked\r\n\
            \r\n\
            B\r\n\
            foo bar baz\r\n\
            0\r\n\r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: POST,
            url: "http://{addr}/chunks",
            // use a stream to "hide" that the full amount is known
            body_stream: (futures_util::stream::once(async {
                Ok::<_, Infallible>(Bytes::from("foo bar baz"))
            })),
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_post_empty,

    server:
        expected: "\
            POST /empty HTTP/1.1\r\n\
            content-length: 0\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: POST,
            url: "http://{addr}/empty",
            headers: {
                "Content-Length" => "0",
            },
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_head_ignores_body,

    server:
        expected: "\
            HEAD /head HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            content-Length: 11\r\n\
            \r\n\
            Hello World\
            ",

    client:
        request: {
            method: HEAD,
            url: "http://{addr}/head",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_response_transfer_encoding_not_chunked,

    server:
        expected: "\
            GET /te-not-chunked HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            transfer-encoding: yolo\r\n\
            \r\n\
            hallo\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/te-not-chunked",
        },
        response:
            status: OK,
            headers: {
                "transfer-encoding" => "yolo",
            },
            body: &b"hallo"[..],
}

test! {
    name: client_pipeline_responses_extra,

    server:
        expected: "\
            GET /pipe HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            \r\n\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/pipe",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_requires_absolute_uri,

    server:
        expected: "won't get here {addr}",
        reply: "won't reply",

    client:
        request: {
            method: GET,
            url: "/relative-{addr}",
        },
        error: |err| err.to_string() == "client requires absolute-form URIs",
}

test! {
    name: client_error_unexpected_eof,

    server:
        expected: "\
            GET /err HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            ", // unexpected eof before double CRLF

    client:
        request: {
            method: GET,
            url: "http://{addr}/err",
        },
        error: |err| err.is_incomplete_message(),
}

test! {
    name: client_error_parse_version,

    server:
        expected: "\
            GET /err HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HEAT/1.1 200 OK\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/err",
        },
        // should get a Parse(Version) error
        error: |err| err.is_parse(),

}

test! {
    name: client_error_parse_too_large,

    server:
        expected: "\
            GET /err HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: {
            let long_header = "A".repeat(500_000);
            format!("\
                HTTP/1.1 200 OK\r\n\
                {}: {}\r\n\
                \r\n\
                ",
                long_header,
                long_header,
            )
        },

    client:
        request: {
            method: GET,
            url: "http://{addr}/err",
        },
        // should get a Parse(TooLarge) error
        error: |err| err.is_parse() && err.is_parse_too_large(),

}

test! {
    name: client_error_parse_status_out_of_range,

    server:
        expected: "\
            GET /err HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 001 OK\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/err",
        },
        // should get a Parse(Status) error
        error: |err| err.is_parse() && err.is_parse_status(),
}

test! {
    name: client_error_parse_status_syntactically_invalid,

    server:
        expected: "\
            GET /err HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 1 OK\r\n\
            \r\n\
            ",

    client:
        request: {
            method: GET,
            url: "http://{addr}/err",
        },
        // should get a Parse(Status) error
        error: |err| err.is_parse() && err.is_parse_status(),
}

test! {
    name: client_100_continue,

    server:
        expected: "\
            POST /continue HTTP/1.1\r\n\
            content-length: 7\r\n\
            host: {addr}\r\n\
            \r\n\
            foo bar\
            ",
        reply: "\
            HTTP/1.1 100 Continue\r\n\
            \r\n\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            \r\n\
            ",

    client:
        request: {
            method: POST,
            url: "http://{addr}/continue",
            headers: {
                "Content-Length" => "7",
            },
            body: "foo bar",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_connect_method,

    server:
        expected: "\
            CONNECT {addr} HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            \r\n\
            ",

    client:
        request: {
            method: CONNECT,
            url: "{addr}",
        },
        response:
            status: OK,
            headers: {},
            body: None,

}

test! {
    name: client_connect_method_with_absolute_uri,

    server:
        expected: "\
            CONNECT {addr} HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            \r\n\
            ",

    client:
        request: {
            method: CONNECT,
            url: "http://{addr}",
        },
        response:
            status: OK,
            headers: {},
            body: None,

}

test! {
    name: client_set_host_false,

    server:
        // {addr} is here because format! requires it to exist in the string
        expected: "\
            GET /no-host/{addr} HTTP/1.1\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            \r\n\
            ",

    client:
        options: {
            set_host: false,
        },
        request: {
            method: GET,
            url: "http://{addr}/no-host/{addr}",
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_set_http1_title_case_headers,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            X-Test-Header: test\r\n\
            Host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            \r\n\
            ",

    client:
        options: {
            title_case_headers: true,
        },
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "X-Test-Header" => "test",
            },
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

test! {
    name: client_h1_rejects_http2,

    server:
        expected: "won't get here {addr}",
        reply: "won't reply",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            version: HTTP_2,
        },
        error: |err| err.to_string() == "request has unsupported HTTP version",
}

test! {
    name: client_always_rejects_http09,

    server:
        expected: "won't get here {addr}",
        reply: "won't reply",

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            version: HTTP_09,
        },
        error: |err| err.to_string() == "request has unsupported HTTP version",
}

test! {
    name: client_handles_contentlength_values_on_same_line,

    server:
        expected: "GET /foo HTTP/1.1\r\nhost: {addr}\r\n\r\n",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 3,3\r\n\
            Content-Length: 3,3\r\n\
            \r\n\
            abc\r\n",

    client:
        request: {
            method: GET,
            url: "http://{addr}/foo",
        },
        response:
            status: OK,
            headers: {
            },
            body: &b"abc"[..],
}

test! {
    name: client_allows_http09_when_requested,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "Mmmmh, baguettes.",

    client:
        options: {
            http09_responses: true,
        },
        request: {
            method: GET,
            url: "http://{addr}/",
        },
        response:
            status: OK,
            headers: {},
            body: &b"Mmmmh, baguettes."[..],
}

test! {
    name: client_obs_fold_headers,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: "\
            HTTP/1.1 200 OK\r\n\
            Content-Length: 0\r\n\
            Fold: just\r\n some\r\n\t folding\r\n\
            \r\n\
            ",

    client:
        options: {
            allow_obsolete_multiline_headers_in_responses: true,
        },
        request: {
            method: GET,
            url: "http://{addr}/",
        },
        response:
            status: OK,
            headers: {
                "fold" => "just some folding",
            },
            body: None,
}

// https://github.com/hyperium/hyper/issues/4195
test! {
    name: client_hop_by_hop_headers,

    server:
        expected: "\
            GET / HTTP/1.1\r\n\
            connection: close, x-hop\r\n\
            x-hop: ...\r\n\
            host: {addr}\r\n\
            \r\n\
            ",
        reply: REPLY_OK,

    client:
        request: {
            method: GET,
            url: "http://{addr}/",
            headers: {
                "connection" => "close, x-hop",
                "x-hop" => "...",
            },
        },
        response:
            status: OK,
            headers: {},
            body: None,
}

mod conn {
    use std::error::Error;
    use std::io::{self, Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::pin::Pin;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::task::{Context, Poll};
    use std::thread;
    use std::time::Duration;

    use bytes::{Buf, Bytes};
    use futures_channel::{mpsc, oneshot};
    use futures_util::future::{self, poll_fn, FutureExt, TryFutureExt};
    use http_body_util::combinators::BoxBody;
    use http_body_util::{BodyExt, Empty, Full, StreamBody};
    use hyper::rt::Timer;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
    use tokio::net::{TcpListener as TkTcpListener, TcpStream};

    use hyper::body::{Body, Frame};
    use hyper::client::conn;
    use hyper::upgrade::OnUpgrade;
    use hyper::{Method, Request, Response, StatusCode};

    use super::{concat, s, support, tcp_connect, FutureHyperExt};

    use support::{TokioExecutor, TokioIo, TokioTimer};

    fn setup_logger() {
        let _ = pretty_env_logger::try_init();
    }

    async fn setup_tk_test_server() -> (TkTcpListener, SocketAddr) {
        setup_logger();
        let listener = TkTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        (listener, addr)
    }

    fn setup_std_test_server() -> (TcpListener, SocketAddr) {
        setup_logger();
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        (listener, addr)
    }

    fn setup_duplex_test_server() -> (DuplexStream, DuplexStream, SocketAddr) {
        use std::net::{IpAddr, Ipv6Addr};
        setup_logger();

        const BUF_SIZE: usize = 1024;
        let (ioa, iob) = tokio::io::duplex(BUF_SIZE);

        /// A test address inside the 'documentation' address range.
        /// See: <https://www.iana.org/assignments/iana-ipv6-special-registry/iana-ipv6-special-registry.xhtml>
        const TEST_ADDR: IpAddr = IpAddr::V6(Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 1));
        const TEST_SOCKET: SocketAddr = SocketAddr::new(TEST_ADDR, 8080);

        (ioa, iob, TEST_SOCKET)
    }

    #[tokio::test]
    async fn get() {
        let (listener, addr) = setup_tk_test_server().await;

        let server = async move {
            let mut sock = listener.accept().await.unwrap().0;
            let mut buf = [0; 4096];
            let n = sock.read(&mut buf).await.expect("read 1");

            // Notably:
            // - Just a path, since just a path was set
            // - No host, since no host was set
            let expected = "GET /a HTTP/1.1\r\n\r\n";
            assert_eq!(s(&buf[..n]), expected);

            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };

        let client = async move {
            let tcp = tcp_connect(&addr).await.expect("connect");
            let (mut client, conn) = conn::http1::handshake(tcp).await.expect("handshake");

            tokio::task::spawn(async move {
                conn.await.expect("http conn");
            });

            let req = Request::builder()
                .uri("/a")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let mut res = client.send_request(req).await.expect("send_request");
            assert_eq!(res.status(), hyper::StatusCode::OK);
            assert!(res.body_mut().frame().await.is_none());
        };

        future::join(server, client).await;
    }

    #[tokio::test]
    async fn get_custom_reason_phrase() {
        let (listener, addr) = setup_tk_test_server().await;

        let server = async move {
            let mut sock = listener.accept().await.unwrap().0;
            let mut buf = [0; 4096];
            let n = sock.read(&mut buf).await.expect("read 1");

            // Notably:
            // - Just a path, since just a path was set
            // - No host, since no host was set
            let expected = "GET /a HTTP/1.1\r\n\r\n";
            assert_eq!(s(&buf[..n]), expected);

            sock.write_all(b"HTTP/1.1 200 Alright\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };

        let client = async move {
            let tcp = tcp_connect(&addr).await.expect("connect");
            let (mut client, conn) = conn::http1::handshake(tcp).await.expect("handshake");

            tokio::task::spawn(async move {
                conn.await.expect("http conn");
            });

            let req = Request::builder()
                .uri("/a")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let mut res = client.send_request(req).await.expect("send_request");
            assert_eq!(res.status(), hyper::StatusCode::OK);
            assert_eq!(
                res.extensions()
                    .get::<hyper::ext::ReasonPhrase>()
                    .expect("custom reason phrase is present")
                    .as_bytes(),
                &b"Alright"[..]
            );
            assert_eq!(res.headers().len(), 1);
            assert_eq!(
                res.headers().get(http::header::CONTENT_LENGTH).unwrap(),
                "0"
            );
            assert!(res.body_mut().frame().await.is_none());
        };

        future::join(server, client).await;
    }

    #[test]
    fn incoming_content_length() {
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx1, rx1) = oneshot::channel();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            let n = sock.read(&mut buf).expect("read 1");

            let expected = "GET / HTTP/1.1\r\n\r\n";
            assert_eq!(s(&buf[..n]), expected);

            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                .unwrap();
            let _ = tx1.send(());
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let (mut client, conn) = rt.block_on(conn::http1::handshake(tcp)).unwrap();

        rt.spawn(conn.map_err(|e| panic!("conn error: {}", e)).map(|_| ()));

        let req = Request::builder()
            .uri("/")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res = client.send_request(req).and_then(move |mut res| {
            assert_eq!(res.status(), hyper::StatusCode::OK);
            assert_eq!(res.body().size_hint().exact(), Some(5));
            assert!(!res.body().is_end_stream());
            poll_fn(move |ctx| Pin::new(res.body_mut()).poll_frame(ctx)).map(Option::unwrap)
        });

        let rx = rx1.expect("thread panicked");
        let rx = rx.then(|_| TokioTimer.sleep(Duration::from_millis(200)));
        let chunk = rt.block_on(future::join(res, rx).map(|r| r.0)).unwrap();
        assert_eq!(chunk.data_ref().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn dropped_conn_sends_incomplete_body_error() {
        let (listener, addr) = setup_tk_test_server().await;
        let (release_tx, release_rx) = oneshot::channel();

        let server = async move {
            let mut sock = listener.accept().await.unwrap().0;
            let mut buf = [0; 4096];
            let n = sock.read(&mut buf).await.expect("read 1");

            let expected = "GET / HTTP/1.1\r\n\r\n";
            assert_eq!(s(&buf[..n]), expected);

            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n")
                .await
                .unwrap();

            release_rx.await.expect("release server");
        };

        let client = async move {
            let tcp = tcp_connect(&addr).await.expect("connect");
            let (mut client, conn) = conn::http1::handshake(tcp).await.expect("handshake");

            let conn = tokio::task::spawn(async move {
                conn.await.expect("http conn");
            });

            let req = Request::builder()
                .uri("/")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let mut res = client.send_request(req).await.expect("send_request");
            assert_eq!(res.status(), hyper::StatusCode::OK);
            assert_eq!(res.body().size_hint().exact(), Some(5));
            assert!(!res.body().is_end_stream());

            conn.abort();
            let err = conn.await.expect_err("conn task should be aborted");
            assert!(err.is_cancelled(), "{err:?}");

            let err = res
                .body_mut()
                .frame()
                .await
                .expect("body frame")
                .unwrap_err();
            assert!(err.is_incomplete_message(), "{err:?}");

            release_tx.send(()).expect("release server");
        };

        future::join(server, client).await;
    }

    #[test]
    fn aborted_body_isnt_completed() {
        let _ = ::pretty_env_logger::try_init();
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx, rx) = oneshot::channel();
        let server = thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let expected = "POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n";
            let mut buf = vec![0; expected.len()];
            sock.read_exact(&mut buf).expect("read 1");
            assert_eq!(s(&buf), expected);

            let _ = tx.send(());

            assert_eq!(sock.read(&mut buf).expect("read 2"), 0);
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let (mut client, conn) = rt.block_on(conn::http1::handshake(tcp)).unwrap();

        rt.spawn(conn.map_err(|e| panic!("conn error: {}", e)).map(|_| ()));

        let (mut sender, recv) =
            mpsc::channel::<Result<Frame<Bytes>, Box<dyn Error + Send + Sync>>>(0);

        let sender = thread::spawn(move || {
            sender
                .try_send(Ok(Frame::data("hello".into())))
                .expect("try_send_data");
            support::runtime().block_on(rx).unwrap();

            // Aborts the body in an abnormal fashion.
            let _ = sender.try_send(Err(Box::new(std::io::Error::new(
                io::ErrorKind::Other,
                "body write aborted",
            ))));
        });

        let req = Request::builder()
            .method(Method::POST)
            .uri("/")
            .body(StreamBody::new(recv))
            .unwrap();
        let res = client.send_request(req);
        rt.block_on(res).unwrap_err();

        server.join().expect("server thread panicked");
        sender.join().expect("sender thread panicked");
    }

    #[test]
    fn uri_absolute_form() {
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx1, rx1) = oneshot::channel();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            let n = sock.read(&mut buf).expect("read 1");

            // Notably:
            // - Still no Host header, since it wasn't set
            let expected = "GET http://hyper.local/a HTTP/1.1\r\n\r\n";
            assert_eq!(s(&buf[..n]), expected);

            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            let _ = tx1.send(());
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let (mut client, conn) = rt.block_on(conn::http1::handshake(tcp)).unwrap();

        rt.spawn(conn.map_err(|e| panic!("conn error: {}", e)).map(|_| ()));

        let req = Request::builder()
            .uri("http://hyper.local/a")
            .body(Empty::<Bytes>::new())
            .unwrap();

        let res = client.send_request(req).and_then(move |res| {
            assert_eq!(res.status(), hyper::StatusCode::OK);
            concat(res)
        });
        let rx = rx1.expect("thread panicked");
        let rx = rx.then(|_| TokioTimer.sleep(Duration::from_millis(200)));
        rt.block_on(future::join(res, rx).map(|r| r.0)).unwrap();
    }

    #[test]
    fn http1_conn_coerces_http2_request() {
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx1, rx1) = oneshot::channel();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            let n = sock.read(&mut buf).expect("read 1");

            // Not HTTP/2, nor panicked
            let expected = "GET /a HTTP/1.1\r\n\r\n";
            assert_eq!(s(&buf[..n]), expected);

            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            let _ = tx1.send(());
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let (mut client, conn) = rt.block_on(conn::http1::handshake(tcp)).unwrap();

        rt.spawn(conn.map_err(|e| panic!("conn error: {}", e)).map(|_| ()));

        let req = Request::builder()
            .uri("/a")
            .version(hyper::Version::HTTP_2)
            .body(Empty::<Bytes>::new())
            .unwrap();

        let res = client.send_request(req).and_then(move |res| {
            assert_eq!(res.status(), hyper::StatusCode::OK);
            concat(res)
        });
        let rx = rx1.expect("thread panicked");
        let rx = rx.then(|_| TokioTimer.sleep(Duration::from_millis(200)));
        rt.block_on(future::join(res, rx).map(|r| r.0)).unwrap();
    }

    #[tokio::test]
    async fn http1_conn_coerces_http2_streaming_request() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (client_io, server_io) = tokio::io::duplex(1024);
            let svc = hyper::service::service_fn(|req: Request<hyper::body::Incoming>| async {
                assert_eq!(req.method(), Method::POST);
                assert_eq!(req.version(), hyper::Version::HTTP_11);
                let chunked = req.headers().get("transfer-encoding").cloned();
                let body = concat(req).await?;
                assert_eq!(body, "hello world");
                assert_eq!(chunked.as_ref().unwrap(), "chunked");
                Ok::<_, hyper::Error>(Response::new(Full::new(body)))
            });
            let server = tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(server_io), svc),
            );

            let (mut client, connection) = conn::http1::handshake(TokioIo::new(client_io))
                .await
                .unwrap();
            let connection = tokio::spawn(connection);
            let body = StreamBody::new(futures_util::stream::iter([
                Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from_static(b"hello"))),
                Ok(Frame::data(Bytes::from_static(b" world"))),
            ]));
            assert_eq!(body.size_hint().exact(), None);
            let req = Request::post("/a")
                .version(hyper::Version::HTTP_2)
                .body(body)
                .unwrap();

            let response = client.send_request(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(concat(response).await.unwrap(), "hello world");

            drop(client);
            connection.await.unwrap().unwrap();
            server.await.unwrap().unwrap();
        })
        .await
        .expect("coerced request body should reach the server");
    }

    #[test]
    fn pipeline() {
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx1, rx1) = oneshot::channel();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            sock.read(&mut buf).expect("read 1");
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();

            let _ = tx1.send(Ok::<_, ()>(()));
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let (mut client, conn) = rt.block_on(conn::http1::handshake(tcp)).unwrap();

        rt.spawn(conn.map_err(|e| panic!("conn error: {}", e)).map(|_| ()));

        let req = Request::builder()
            .uri("/a")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res1 = client.send_request(req).and_then(move |res| {
            assert_eq!(res.status(), hyper::StatusCode::OK);
            concat(res)
        });

        // pipelined request will hit NotReady, and thus should return an Error::Cancel
        let req = Request::builder()
            .uri("/b")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res2 = client.send_request(req).map(|result| {
            let err = result.expect_err("res2");
            assert!(err.is_canceled(), "err not canceled, {:?}", err);
            Ok::<_, ()>(())
        });

        let rx = rx1.expect("thread panicked");
        let rx = rx.then(|_| TokioTimer.sleep(Duration::from_millis(200)));
        rt.block_on(future::join3(res1, res2, rx).map(|r| r.0))
            .unwrap();
    }

    #[test]
    fn upgrade() {
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx1, rx1) = oneshot::channel();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            sock.read(&mut buf).expect("read 1");
            sock.write_all(
                b"\
                HTTP/1.1 101 Switching Protocols\r\n\
                Upgrade: foobar\r\n\
                \r\n\
                foobar=ready\
            ",
            )
            .unwrap();
            let _ = tx1.send(());

            let n = sock.read(&mut buf).expect("read 2");
            assert_eq!(&buf[..n], b"foo=bar");
            sock.write_all(b"bar=foo").expect("write 2");
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let io = DebugStream {
            tcp,
            shutdown_called: false,
        };

        let (mut client, mut conn) = rt.block_on(conn::http1::handshake(io)).unwrap();

        {
            let until_upgrade = poll_fn(|ctx| conn.poll_without_shutdown(ctx));

            let req = Request::builder()
                .uri("/a")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let res = client.send_request(req).and_then(move |res| {
                assert_eq!(res.status(), hyper::StatusCode::SWITCHING_PROTOCOLS);
                assert_eq!(res.headers()["Upgrade"], "foobar");
                concat(res)
            });

            let rx = rx1.expect("thread panicked");
            let rx = rx.then(|_| TokioTimer.sleep(Duration::from_millis(200)));
            rt.block_on(future::join3(until_upgrade, res, rx).map(|r| r.0))
                .unwrap();

            // should not be ready now
            rt.block_on(poll_fn(|ctx| {
                assert!(client.poll_ready(ctx).is_pending());
                Poll::Ready(Ok::<_, ()>(()))
            }))
            .unwrap();
        }

        let parts = conn.into_parts();
        let io = parts.io;
        let buf = parts.read_buf;

        assert_eq!(buf, b"foobar=ready"[..]);
        assert!(!io.shutdown_called, "upgrade shouldn't shutdown AsyncWrite");
        rt.block_on(poll_fn(|ctx| {
            let ready = client.poll_ready(ctx);
            assert!(matches!(ready, Poll::Ready(Err(_))));
            ready
        }))
        .unwrap_err();

        let mut io = io.tcp.inner();
        let mut vec = vec![];
        rt.block_on(io.write_all(b"foo=bar")).unwrap();
        rt.block_on(io.read_to_end(&mut vec)).unwrap();
        assert_eq!(vec, b"bar=foo");
    }

    #[test]
    fn connect_method() {
        let (server, addr) = setup_std_test_server();
        let rt = support::runtime();

        let (tx1, rx1) = oneshot::channel();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            sock.read(&mut buf).expect("read 1");
            sock.write_all(
                b"\
                HTTP/1.1 200 OK\r\n\
                \r\n\
                foobar=ready\
            ",
            )
            .unwrap();
            let _ = tx1.send(Ok::<_, ()>(()));

            let n = sock.read(&mut buf).expect("read 2");
            assert_eq!(&buf[..n], b"foo=bar", "sock read 2 bytes");
            sock.write_all(b"bar=foo").expect("write 2");
        });

        let tcp = rt.block_on(tcp_connect(&addr)).unwrap();

        let io = DebugStream {
            tcp,
            shutdown_called: false,
        };

        let (mut client, mut conn) = rt.block_on(conn::http1::handshake(io)).unwrap();

        {
            let until_tunneled = poll_fn(|ctx| conn.poll_without_shutdown(ctx));

            let req = Request::builder()
                .method("CONNECT")
                .uri(addr.to_string())
                .body(Empty::<Bytes>::new())
                .unwrap();
            let res = client
                .send_request(req)
                .and_then(move |res| {
                    assert_eq!(res.status(), hyper::StatusCode::OK);
                    concat(res)
                })
                .map_ok(|body| {
                    assert_eq!(body.as_ref(), b"");
                });

            let rx = rx1.expect("thread panicked");
            let rx = rx.then(|_| TokioTimer.sleep(Duration::from_millis(200)));
            rt.block_on(future::join3(until_tunneled, res, rx).map(|r| r.0))
                .unwrap();

            // should not be ready now
            rt.block_on(poll_fn(|ctx| {
                assert!(client.poll_ready(ctx).is_pending());
                Poll::Ready(Ok::<_, ()>(()))
            }))
            .unwrap();
        }

        let parts = conn.into_parts();
        let io = parts.io;
        let buf = parts.read_buf;

        assert_eq!(buf, b"foobar=ready"[..]);
        assert!(!io.shutdown_called, "tunnel shouldn't shutdown AsyncWrite");

        rt.block_on(poll_fn(|ctx| {
            let ready = client.poll_ready(ctx);
            assert!(matches!(ready, Poll::Ready(Err(_))));
            ready
        }))
        .unwrap_err();

        let mut io = io.tcp.inner();
        let mut vec = vec![];
        rt.block_on(io.write_all(b"foo=bar")).unwrap();
        rt.block_on(io.read_to_end(&mut vec)).unwrap();
        assert_eq!(vec, b"bar=foo");
    }

    #[tokio::test]
    async fn client_100_then_http09() {
        let (server, addr) = setup_std_test_server();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            sock.read(&mut buf).expect("read 1");
            sock.write_all(
                b"\
                HTTP/1.1 100 Continue\r\n\
                Content-Type: text/plain\r\n\
                Server: BaseHTTP/0.6 Python/3.12.5\r\n\
                Date: Mon, 16 Dec 2024 03:08:27 GMT\r\n\
            ",
            )
            .unwrap();
            // That it's separate writes is important to this test
            thread::sleep(Duration::from_millis(50));
            sock.write_all(
                b"\
                \r\n\
            ",
            )
            .expect("write 2");
            thread::sleep(Duration::from_millis(50));
            sock.write_all(
                b"\
                This is a sample text/plain document, without final headers.\
                \n\n\
            ",
            )
            .expect("write 3");
        });

        let tcp = tcp_connect(&addr).await.unwrap();

        let (mut client, conn) = conn::http1::Builder::new()
            .http09_responses(true)
            .handshake(tcp)
            .await
            .unwrap();

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .uri("/a")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let _res = client.send_request(req).await.expect("send_request");
    }

    #[tokio::test]
    async fn client_max_header_size_exceeded() {
        let (server, addr) = setup_std_test_server();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            let mut buf = [0; 1024];
            sock.read(&mut buf).unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nX-Long: ").unwrap();
            sock.write_all(&[b'a'; 1000]).unwrap();
            sock.write_all(b"\r\n\r\n").unwrap();
        });

        let tcp = tcp_connect(&addr).await.unwrap();

        let (mut client, conn) = conn::http1::Builder::new()
            .max_header_size(512)
            .handshake(tcp)
            .await
            .unwrap();

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .uri("/a")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let err = client.send_request(req).await.unwrap_err();
        assert!(err.is_parse_too_large());
    }

    #[tokio::test]
    async fn client_max_header_size_accepted() {
        let (server, addr) = setup_std_test_server();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            let mut buf = [0; 1024];
            sock.read(&mut buf).unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });

        let tcp = tcp_connect(&addr).await.unwrap();

        let (mut client, conn) = conn::http1::Builder::new()
            .max_header_size(512)
            .handshake(tcp)
            .await
            .unwrap();

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .uri("/a")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res = client.send_request(req).await.expect("send_request");
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn client_on_informational_ext() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let (server, addr) = setup_std_test_server();

        thread::spawn(move || {
            let mut sock = server.accept().unwrap().0;
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 4096];
            sock.read(&mut buf).expect("read 1");
            sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .unwrap();
        });

        let tcp = tcp_connect(&addr).await.unwrap();

        let (mut client, conn) = conn::http1::handshake(tcp).await.unwrap();

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut req = Request::builder()
            .uri("/a")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let cnt = Arc::new(AtomicUsize::new(0));
        let cnt2 = cnt.clone();
        hyper::ext::on_informational(&mut req, move |res| {
            assert_eq!(res.status(), 100);
            cnt2.fetch_add(1, Ordering::Relaxed);
        });
        let _res = client.send_request(req).await.expect("send_request");
        assert_eq!(1, cnt.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn test_try_send_request() {
        use std::future::Future;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let (io_srv, io_cli) = tokio_test::io::Builder::new()
            .write(b"GET / HTTP/1.1\r\n\r\n")
            .read(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .build_with_handle();

        tokio::spawn(async move {
            let _io = io_cli;
            let _ = done_rx.await;
        });

        // make polling fair by putting both in spawns
        tokio::spawn(async move {
            let io = TokioIo::new(io_srv);
            let (mut client, mut conn) = conn::http1::Builder::new()
                .handshake::<_, Empty<Bytes>>(io)
                .await
                .expect("http handshake");

            // get the conn ready
            assert!(
                future::poll_fn(|cx| Poll::Ready(Pin::new(&mut conn).poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(client.is_ready());

            // use the connection once
            let mut fut1 = std::pin::pin!(client.send_request(http::Request::new(Empty::new())));
            let _res1 = future::poll_fn(|cx| loop {
                if let Poll::Ready(res) = fut1.as_mut().poll(cx) {
                    return Poll::Ready(res);
                }
                return match Pin::new(&mut conn).poll(cx) {
                    Poll::Ready(_) => panic!("ruh roh"),
                    Poll::Pending => Poll::Pending,
                };
            })
            .await
            .expect("resp 1");

            assert!(client.is_ready());

            // simulate the server dropping the conn
            let _ = done_tx.send(());
            // let the server task die
            tokio::task::yield_now().await;

            let mut fut2 =
                std::pin::pin!(client.try_send_request(http::Request::new(Empty::new())));
            let poll1 = future::poll_fn(|cx| Poll::Ready(fut2.as_mut().poll(cx))).await;
            assert!(poll1.is_pending(), "not already known to error");

            let mut conn_opt = Some(conn);
            // wasn't a known error, req is in queue, and now the next poll, the
            // conn will be noticed as errored
            let mut err = future::poll_fn(|cx| {
                loop {
                    if let Poll::Ready(res) = fut2.as_mut().poll(cx) {
                        return Poll::Ready(res);
                    }
                    if let Some(conn) = &mut conn_opt {
                        match Pin::new(conn).poll(cx) {
                            Poll::Ready(_) => {
                                conn_opt = None;
                            } // ok
                            Poll::Pending => return Poll::Pending,
                        };
                    }
                }
            })
            .await
            .expect_err("resp 2");

            assert!(err.take_message().is_some(), "request was returned");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn http2_shutdown_drains_queued_request_before_resolving() {
        use std::future::Future;

        #[derive(Clone)]
        struct CaptureExecutor(std::sync::mpsc::Sender<Pin<Box<dyn Future<Output = ()> + Send>>>);

        impl<F> hyper::rt::Executor<F> for CaptureExecutor
        where
            F: Future<Output = ()> + Send + 'static,
        {
            fn execute(&self, future: F) {
                self.0.send(Box::pin(future)).unwrap();
            }
        }

        let (io, peer) = tokio::io::duplex(4096);
        let (tasks_tx, tasks_rx) = std::sync::mpsc::channel();
        let (mut client, mut conn) = conn::http2::Builder::new(CaptureExecutor(tasks_tx))
            .handshake::<_, Empty<Bytes>>(TokioIo::new(io))
            .await
            .unwrap();

        drop(peer);
        // Finish the transport task without polling the request dispatcher.
        let connection_task = tasks_rx.try_recv().unwrap();
        tokio::time::timeout(Duration::from_secs(5), connection_task)
            .await
            .expect("transport task should finish");

        let response = client.try_send_request(Request::new(Empty::<Bytes>::new()));

        let first_poll = future::poll_fn(|cx| {
            // Force the dispatch receiver to yield even though a request is queued.
            loop {
                let budget = tokio::task::consume_budget();
                tokio::pin!(budget);
                if budget.poll(cx).is_pending() {
                    break;
                }
            }
            Poll::Ready(Pin::new(&mut conn).poll(cx))
        })
        .await;
        assert!(
            first_poll.is_pending(),
            "shutdown must wait for dispatch to drain"
        );

        let _ = tokio::time::timeout(Duration::from_secs(5), &mut conn)
            .await
            .expect("connection should finish draining");
        let err = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .expect("queued request should be canceled while connection is retained")
            .expect_err("request should fail");
        assert!(err.error().is_canceled());
        assert!(
            err.message().is_some(),
            "unsent request should be recoverable"
        );
        drop(conn);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http2_goaway_after_send_request_keeps_stream() {
        use std::task::{Wake, Waker};

        const SETTINGS_AND_ACK: &[u8] = b"\0\0\0\x04\0\0\0\0\0\0\0\0\x04\x01\0\0\0\0";
        const GOAWAY_LAST_STREAM_1: &[u8] = b"\0\0\x08\x07\0\0\0\0\0\0\0\0\x01\0\0\0\0";
        const STREAM_1_STATUS_200: &[u8] = b"\0\0\x01\x01\x05\0\0\0\x01\x88";
        const HEADERS_FRAME: u8 = 1;

        const CONNECTING: usize = 0;
        const WAITING_FOR_REQUEST: usize = 1;
        const REQUEST_QUEUED: usize = 2;
        const GOAWAY_READ: usize = 3;

        #[derive(Clone)]
        struct Gate {
            state: Arc<AtomicUsize>,
            delay: usize,
        }

        impl Gate {
            fn wait_for(&self, state: usize) {
                while self.state.load(Ordering::SeqCst) != state {
                    thread::yield_now();
                }
            }
        }

        struct GateWaker {
            gate: Gate,
            inner: Waker,
        }

        impl Wake for GateWaker {
            fn wake(self: Arc<Self>) {
                let queued = self.gate.state.compare_exchange(
                    WAITING_FOR_REQUEST,
                    REQUEST_QUEUED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                if queued.is_ok() {
                    self.gate.wait_for(GOAWAY_READ);
                    for _ in 0..self.gate.delay {
                        std::hint::spin_loop();
                    }
                }
                self.inner.wake_by_ref();
            }
        }

        #[derive(Clone)]
        struct GateExecutor(Gate);

        impl<F> hyper::rt::Executor<F> for GateExecutor
        where
            F: std::future::Future<Output = ()> + Send + 'static,
        {
            fn execute(&self, future: F) {
                let gate = self.0.clone();
                let mut future = Box::pin(future);
                tokio::spawn(poll_fn(move |cx| {
                    let waker = Waker::from(Arc::new(GateWaker {
                        gate: gate.clone(),
                        inner: cx.waker().clone(),
                    }));
                    future.as_mut().poll(&mut Context::from_waker(&waker))
                }));
            }
        }

        struct GoAwayIo {
            gate: Gate,
            reads: usize,
            waiting_tx: Option<oneshot::Sender<()>>,
            got_headers: bool,
        }

        impl hyper::rt::Read for GoAwayIo {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                mut buf: hyper::rt::ReadBufCursor<'_>,
            ) -> Poll<io::Result<()>> {
                self.reads += 1;
                match self.reads {
                    1 => buf.put_slice(SETTINGS_AND_ACK),
                    2 => {
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    3 => {
                        self.gate.state.store(WAITING_FOR_REQUEST, Ordering::SeqCst);
                        let _ = self.waiting_tx.take().unwrap().send(());
                        self.gate.wait_for(REQUEST_QUEUED);
                        self.gate.state.store(GOAWAY_READ, Ordering::SeqCst);
                        buf.put_slice(GOAWAY_LAST_STREAM_1);
                    }
                    _ if self.got_headers => {
                        self.got_headers = false;
                        buf.put_slice(STREAM_1_STATUS_200);
                    }
                    _ => return Poll::Pending,
                }
                Poll::Ready(Ok(()))
            }
        }

        impl hyper::rt::Write for GoAwayIo {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.reads >= 3 && buf.get(3) == Some(&HEADERS_FRAME) {
                    self.got_headers = true;
                    cx.waker().wake_by_ref();
                }
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        for attempt in 0..2_000 {
            let gate = Gate {
                state: Arc::new(AtomicUsize::new(CONNECTING)),
                delay: attempt % 100,
            };
            let (waiting_tx, waiting_rx) = oneshot::channel();
            let io = GoAwayIo {
                gate: gate.clone(),
                reads: 0,
                waiting_tx: Some(waiting_tx),
                got_headers: false,
            };
            let (mut client, conn) = conn::http2::Builder::new(GateExecutor(gate))
                .handshake::<_, Empty<Bytes>>(io)
                .await
                .unwrap();
            waiting_rx.await.unwrap();

            tokio::spawn(conn);
            let response = client.send_request(Request::new(Empty::new()));
            let response = tokio::time::timeout(Duration::from_secs(5), response)
                .await
                .expect("response in time")
                .unwrap_or_else(|err| panic!("attempt {attempt}: {err:?}"));
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn http2_detect_conn_eof() {
        use futures_util::future;

        let (listener, addr) = setup_tk_test_server().await;

        let (shdn_tx, mut shdn_rx) = tokio::sync::watch::channel(false);
        tokio::task::spawn(async move {
            use hyper::server::conn::http2;
            use hyper::service::service_fn;

            loop {
                tokio::select! {
                    res = listener.accept() => {
                        let (stream, _) = res.unwrap();
                        let stream = TokioIo::new(stream);

                        let service = service_fn(|_:Request<hyper::body::Incoming>| future::ok::<_, hyper::Error>(Response::new(Empty::<Bytes>::new())));

                        let mut shdn_rx = shdn_rx.clone();
                        tokio::task::spawn(async move {
                            let mut conn = http2::Builder::new(TokioExecutor)
                                .serve_connection(stream, service);

                            tokio::select! {
                                res = &mut conn => {
                                    res.unwrap();
                                }
                                _ = shdn_rx.changed() => {
                                    Pin::new(&mut conn).graceful_shutdown();
                                    conn.await.unwrap();
                                }
                            }
                        });
                    }
                    _ = shdn_rx.changed() => {
                        break;
                    }
                }
            }
        });

        let io = tcp_connect(&addr).await.expect("tcp connect");
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::task::spawn(async move {
            conn.await.expect("client conn");
        });

        // Sanity check that client is ready
        future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect("client poll ready sanity");

        let req = Request::builder()
            .uri(format!("http://{}/", addr))
            .body(Empty::<Bytes>::new())
            .expect("request builder");

        client.send_request(req).await.expect("req1 send");

        // Sanity check that client is STILL ready
        future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect("client poll ready after");

        // Trigger the server shutdown...
        let _ = shdn_tx.send(true);

        // Allow time for graceful shutdown roundtrips...
        TokioTimer.sleep(Duration::from_millis(100)).await;

        // After graceful shutdown roundtrips, the client should be closed...
        future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect_err("client should be closed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http2_connect_detect_close() {
        // Regression test for failure to fully close connections when using HTTP2 CONNECT
        // We send 2 requests and then drop them. We should see the connection gracefully close.
        use futures_util::future;
        let (client_io, server_io, addr) = setup_duplex_test_server();
        let (tx, rxx) = oneshot::channel::<()>();

        tokio::task::spawn(async move {
            use hyper::server::conn::http2;
            use hyper::service::service_fn;

            let stream = TokioIo::new(server_io);

            let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                tokio::task::spawn(async move {
                    let io = &mut TokioIo::new(hyper::upgrade::on(req).await.unwrap());
                    io.write_all(b"hello\n").await.unwrap();
                });

                future::ok::<_, hyper::Error>(Response::new(Empty::<Bytes>::new()))
            });

            tokio::task::spawn(async move {
                let conn = http2::Builder::new(TokioExecutor).serve_connection(stream, service);
                let _ = conn.await;
                tx.send(()).unwrap();
            });
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::task::spawn(async move {
            conn.await.expect("client conn");
        });

        // Sanity check that client is ready
        future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect("client poll ready sanity");
        let requests = 2;
        let mut clients = vec![client.clone(), client];
        let (tx, rx) = oneshot::channel::<()>();
        let (tx2, rx2) = oneshot::channel::<()>();
        let mut rxs = vec![rx, rx2];
        for _i in 0..requests {
            let mut client = clients.pop().unwrap();
            let rx = rxs.pop().unwrap();
            let req = Request::builder()
                .method(Method::CONNECT)
                .uri(format!("{}", addr))
                .body(Empty::<Bytes>::new())
                .expect("request builder");

            let resp = client.send_request(req).await.expect("req1 send");
            assert_eq!(resp.status(), 200);
            let upgrade = hyper::upgrade::on(resp).await.unwrap();
            tokio::task::spawn(async move {
                let _ = rx.await;
                drop(upgrade);
            });
        }
        drop(tx);
        drop(tx2);
        tokio::time::timeout(Duration::from_secs(1), rxx)
            .await
            .expect("drop with 1s")
            .expect("tx dropped without sending");
    }

    #[tokio::test]
    async fn http2_keep_alive_detects_unresponsive_server() {
        let (client_io, server_io, _) = setup_duplex_test_server();

        // spawn a server that reads but doesn't write
        tokio::spawn(async move {
            let mut sock = server_io;
            let mut buf = [0u8; 1024];
            loop {
                let n = sock.read(&mut buf).await.expect("server read");
                if n == 0 {
                    // server closed, lets go!
                    break;
                }
            }
        });

        let io = TokioIo::new(client_io);
        let (_client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(Duration::from_secs(1))
            // enable while idle since we aren't sending requests
            .keep_alive_while_idle(true)
            .handshake::<_, hyper::body::Incoming>(io)
            .await
            .expect("http handshake");

        conn.await.expect_err("conn should time out");
    }

    #[tokio::test]
    async fn http2_keep_alive_not_while_idle() {
        // This tests that not setting `http2_keep_alive_while_idle(true)`
        // will use the default behavior which will NOT detect the server
        // is unresponsive while no streams are active.

        let (client_io, server_io, _) = setup_duplex_test_server();

        // spawn a server that reads but doesn't write
        tokio::spawn(async move {
            drain_til_eof(server_io).await.expect("server read");
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(Duration::from_secs(1))
            .handshake::<_, hyper::body::Incoming>(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        // sleep longer than keepalive would trigger
        TokioTimer.sleep(Duration::from_secs(4)).await;

        future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect("client should be open");
    }

    #[tokio::test]
    async fn http2_keep_alive_closes_open_streams() {
        let (client_io, server_io, _addr) = setup_duplex_test_server();

        // spawn a server that reads but doesn't write
        tokio::spawn(async move {
            drain_til_eof(server_io).await.expect("server read");
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(Duration::from_secs(1))
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            let err = conn.await.expect_err("client conn should timeout");
            assert!(err.is_timeout());
        });

        let req = http::Request::new(Empty::<Bytes>::new());
        let err = client
            .send_request(req)
            .await
            .expect_err("request should timeout");
        assert!(err.is_timeout());

        let err = future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect_err("client should be closed");
        assert!(
            err.is_closed(),
            "poll_ready error should be closed: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn http2_keep_alive_with_responsive_server() {
        // Test that a responsive server works just when client keep
        // alive is enabled
        use hyper::service::service_fn;

        let (client_io, server_io, _addr) = setup_duplex_test_server();

        // Spawn an HTTP2 server that reads the whole body and responds
        tokio::spawn(async move {
            let sock = TokioIo::new(server_io);
            hyper::server::conn::http2::Builder::new(TokioExecutor)
                .timer(TokioTimer)
                .serve_connection(
                    sock,
                    service_fn(|req| async move {
                        tokio::spawn(async move {
                            let _ = concat(req.into_body())
                                .await
                                .expect("server req body aggregate");
                        });
                        Ok::<_, hyper::Error>(http::Response::new(Empty::<Bytes>::new()))
                    }),
                )
                .await
                .expect("serve_connection");
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .keep_alive_interval(Duration::from_secs(1))
            .keep_alive_timeout(Duration::from_secs(1))
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        // Use a channel to keep request stream open
        let (_tx, recv) = mpsc::channel::<Result<Frame<Bytes>, Box<dyn Error + Send + Sync>>>(0);
        let req = http::Request::new(StreamBody::new(recv));

        let _resp = client.send_request(req).await.expect("send_request");

        // sleep longer than keepalive would trigger
        TokioTimer.sleep(Duration::from_secs(4)).await;

        future::poll_fn(|ctx| client.poll_ready(ctx))
            .await
            .expect("client should be open");
    }

    #[tokio::test]
    async fn http2_responds_before_consuming_request_body_no_trailers() {
        // Test that a early-response from server works correctly (request body wasn't fully consumed).
        // https://github.com/hyperium/hyper/issues/2872
        use hyper::service::service_fn;

        let _ = pretty_env_logger::try_init();

        let (listener, addr) = setup_tk_test_server().await;

        // Spawn an HTTP2 server that responds before reading the whole request body.
        // It's normal case to decline the request due to headers or size of the body.
        tokio::spawn(async move {
            let sock = TokioIo::new(listener.accept().await.unwrap().0);
            hyper::server::conn::http2::Builder::new(TokioExecutor)
                .timer(TokioTimer)
                .serve_connection(
                    sock,
                    service_fn(|_req| async move {
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(
                            "No bread for you!",
                        ))))
                    }),
                )
                .await
                .expect("serve_connection");
        });

        let io = tcp_connect(&addr).await.expect("tcp connect");
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        // Use a channel to keep request stream open
        let (_tx, recv) = mpsc::channel::<Result<Frame<Bytes>, Box<dyn Error + Send + Sync>>>(0);
        let req = Request::post("/a").body(StreamBody::new(recv)).unwrap();
        let resp = client.send_request(req).await.expect("send_request");
        assert!(resp.status().is_success());

        let (body, trailers) = crate::concat_with_trailers(resp.into_body()).await.unwrap();
        assert_eq!(body.as_ref(), b"No bread for you!");
        assert!(trailers.is_none());
    }

    #[tokio::test]
    async fn http2_responds_before_consuming_request_body_with_trailers() {
        // Test that a early-response from server works correctly (request body wasn't fully consumed).
        // https://github.com/hyperium/hyper/issues/2872
        use hyper::body::{Body, Frame, SizeHint};
        use hyper::header::{HeaderMap, HeaderValue};
        use hyper::service::service_fn;

        let _ = pretty_env_logger::try_init();

        let (listener, addr) = setup_tk_test_server().await;

        /// An `HttpBody` implementation whose `is_end_stream()` will
        /// return `true` after sending trailers.
        pub struct TrailersBody(Option<HeaderMap>);

        impl Body for TrailersBody {
            type Data = bytes::Bytes;
            type Error = hyper::Error;

            fn poll_frame(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                if let Some(trailers) = self.0.take() {
                    Poll::Ready(Some(Ok(Frame::trailers(trailers))))
                } else {
                    Poll::Ready(None)
                }
            }

            fn is_end_stream(&self) -> bool {
                self.0.is_none()
            }

            fn size_hint(&self) -> SizeHint {
                SizeHint::with_exact(0)
            }
        }

        // Spawn an HTTP2 server that responds before reading the whole request body.
        // It's normal case to decline the request due to headers or size of the body.
        tokio::spawn(async move {
            let sock = TokioIo::new(listener.accept().await.unwrap().0);
            hyper::server::conn::http2::Builder::new(TokioExecutor)
                .timer(TokioTimer)
                .serve_connection(
                    sock,
                    service_fn(|_req| async move {
                        let mut trailers = HeaderMap::new();
                        trailers.insert("grpc", HeaderValue::from_static("0"));
                        let body = TrailersBody(Some(trailers));
                        Ok::<_, hyper::Error>(http::Response::new(body))
                    }),
                )
                .await
                .expect("serve_connection");
        });

        let io = tcp_connect(&addr).await.expect("tcp connect");
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        // Use a channel to keep request stream open
        let (_tx, recv) = mpsc::channel::<Result<Frame<Bytes>, Box<dyn Error + Send + Sync>>>(0);
        let req = Request::post("/a").body(StreamBody::new(recv)).unwrap();
        let resp = client.send_request(req).await.expect("send_request");
        assert!(resp.status().is_success());

        let (body, trailers) = crate::concat_with_trailers(resp.into_body()).await.unwrap();

        // No body:
        assert!(body.is_empty());

        // Have our `grpc` trailer:
        let trailers = trailers.expect("response has trailers");
        assert_eq!(trailers.len(), 1);
        assert_eq!(trailers.get("grpc").unwrap(), "0");
    }

    #[tokio::test]
    async fn h2_response_body_reset_without_end_stream() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for content_length in [None, Some("10"), Some("3")] {
                let (client_io, server_io) = tokio::io::duplex(4096);
                let (reset_tx, reset_rx) = oneshot::channel();
                let server = tokio::spawn(async move {
                    let mut h2 = h2::server::handshake(server_io).await.unwrap();
                    let (_request, mut respond) = h2.accept().await.unwrap().unwrap();
                    let mut response = Response::builder();
                    if let Some(length) = content_length {
                        response = response.header("content-length", length);
                    }
                    let mut stream = respond
                        .send_response(response.body(()).unwrap(), false)
                        .unwrap();
                    stream.send_data(Bytes::from_static(b"abc"), false).unwrap();

                    let reset = async move {
                        reset_rx.await.unwrap();
                        stream.send_reset(h2::Reason::NO_ERROR);
                    };
                    let ((), result) = future::join(reset, poll_fn(|cx| h2.poll_closed(cx))).await;
                    result.unwrap();
                });
                let (mut client, connection) = conn::http2::Builder::new(TokioExecutor)
                    .handshake(TokioIo::new(client_io))
                    .await
                    .unwrap();
                let connection = tokio::spawn(connection);
                let request = Request::get("https://localhost/")
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let mut body = client.send_request(request).await.unwrap().into_body();
                // Read the DATA before sending the reset so it reaches the body.
                assert_eq!(
                    body.frame().await.unwrap().unwrap().into_data().unwrap(),
                    "abc"
                );
                reset_tx.send(()).unwrap();

                let err = match body.collect().await {
                    Err(err) => err,
                    Ok(_) => panic!("reset ended the response body cleanly with Content-Length {content_length:?}"),
                };
                let source = err.source().unwrap();
                assert_eq!(
                    source.downcast_ref::<h2::Error>().unwrap().reason(),
                    Some(h2::Reason::NO_ERROR)
                );
                drop(client);
                connection.await.unwrap().unwrap();
                server.await.unwrap();
            }
        })
        .await
        .expect("response body reset test timed out");
    }

    #[tokio::test]
    async fn http2_head_response_size_hint() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for (method, end_stream, trailers, content_length) in [
                (Method::HEAD, true, false, Some("5")),
                (Method::HEAD, false, false, Some("5")),
                (Method::HEAD, false, true, Some("5")),
                (Method::HEAD, false, false, None),
                (Method::GET, false, false, Some("5")),
            ] {
                let (client_io, server_io) = tokio::io::duplex(4096);
                let (finish_tx, finish_rx) = oneshot::channel();
                let expected_body = if method == Method::HEAD {
                    Bytes::new()
                } else {
                    Bytes::from_static(b"hello")
                };
                let response_body = expected_body.clone();
                let expected_method = method.clone();
                let server = tokio::spawn(async move {
                    let mut h2 = h2::server::handshake(server_io).await.unwrap();
                    let (req, mut respond) = h2.accept().await.unwrap().unwrap();
                    assert_eq!(req.method(), expected_method);
                    drop(req);

                    let mut response = Response::builder();
                    if let Some(value) = content_length {
                        response = response.header("content-length", value);
                    }
                    let mut stream = respond
                        .send_response(response.body(()).unwrap(), end_stream)
                        .unwrap();
                    let finish = async move {
                        finish_rx.await.unwrap();
                        if !end_stream {
                            if trailers {
                                let mut headers = hyper::HeaderMap::new();
                                headers.insert("x-finished", "yes".parse().unwrap());
                                stream.send_trailers(headers).unwrap();
                            } else {
                                stream.send_data(response_body, true).unwrap();
                            }
                        }
                    };
                    let ((), result) = future::join(finish, poll_fn(|cx| h2.poll_closed(cx))).await;
                    result.unwrap();
                });

                let (mut client, connection) = conn::http2::Builder::new(TokioExecutor)
                    .handshake(TokioIo::new(client_io))
                    .await
                    .unwrap();
                let connection = tokio::spawn(connection);
                let request = Request::builder()
                    .method(method)
                    .uri("https://localhost/")
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let response = client.send_request(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response
                        .headers()
                        .get("content-length")
                        .map(|v| v.to_str().unwrap()),
                    content_length,
                );
                let mut body = response.into_body();
                assert_eq!(body.size_hint().exact(), Some(expected_body.len() as u64));
                assert_eq!(body.is_end_stream(), end_stream);

                finish_tx.send(()).unwrap();
                let collected = (&mut body).collect().await.unwrap();
                if trailers {
                    assert_eq!(collected.trailers().unwrap()["x-finished"], "yes");
                } else {
                    assert!(collected.trailers().is_none());
                }
                assert_eq!(collected.to_bytes(), expected_body);
                assert_eq!(body.size_hint().exact(), Some(0));
                assert!(body.is_end_stream());
                drop(body);

                drop(client);
                connection.await.unwrap().unwrap();
                server.await.unwrap();
            }
        })
        .await
        .expect("response bodies should complete");
    }

    #[tokio::test]
    async fn h2_connect() {
        let (client_io, server_io, _) = setup_duplex_test_server();

        // Spawn an HTTP2 server that asks for bread and responds with baguette.
        tokio::spawn(async move {
            let sock = server_io;
            let mut h2 = h2::server::handshake(sock).await.unwrap();

            let (req, mut respond) = h2.accept().await.unwrap().unwrap();
            tokio::spawn(async move {
                poll_fn(|cx| h2.poll_closed(cx)).await.unwrap();
            });
            assert_eq!(req.method(), Method::CONNECT);

            let mut body = req.into_body();

            let mut send_stream = respond.send_response(Response::new(()), false).unwrap();

            send_stream.send_data("Bread?".into(), true).unwrap();

            let bytes = body.data().await.unwrap().unwrap();
            assert_eq!(&bytes[..], b"Baguette!");
            let _ = body.flow_control().release_capacity(bytes.len());

            assert!(body.data().await.is_none());
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        let req = Request::connect("localhost")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res = client.send_request(req).await.expect("send_request");
        assert_eq!(res.status(), StatusCode::OK);

        let mut upgraded = TokioIo::new(hyper::upgrade::on(res).await.unwrap());

        let mut vec = vec![];
        upgraded.read_to_end(&mut vec).await.unwrap();
        assert_eq!(s(&vec), "Bread?");

        upgraded.write_all(b"Baguette!").await.unwrap();

        upgraded.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn h2_pending_open_fails_with_connection_error_on_close() {
        // A request parked waiting for a stream slot (the server only
        // allows one concurrent stream and the first is still open) must
        // fail with a connection error when the peer goes away, not with
        // a misleading DispatchGone user error.
        let (client_io, server_io, _) = setup_duplex_test_server();

        tokio::spawn(async move {
            let sock = server_io;
            let mut h2 = h2::server::Builder::new()
                .max_concurrent_streams(1)
                .handshake::<_, bytes::Bytes>(sock)
                .await
                .unwrap();

            // Accept the first request and hold its stream open, so the
            // second request parks waiting for a stream slot.
            let (_req, respond) = h2.accept().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            // Close the connection while the second request is parked.
            drop(respond);
            drop(h2);
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut client2 = client.clone();
        let req1 = Request::builder()
            .uri("http://localhost/")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res1 = tokio::spawn(async move { client.send_request(req1).await });
        let req2 = Request::builder()
            .uri("http://localhost/")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res2 = tokio::spawn(async move { client2.send_request(req2).await });

        // The first request stays open on the server, the second parks.
        // Both fail once the connection closes; the parked one must not
        // come back as a user (DispatchGone) error.
        let err = res2.await.unwrap().expect_err("parked request must fail");
        assert!(
            !err.is_user(),
            "parked request failed with a user error instead of a connection error: {err:?}"
        );
        assert!(
            err.is_canceled(),
            "parked request should fail as canceled when the connection closes: {err:?}"
        );
        let _ = res1.await;
    }

    #[tokio::test]
    async fn h2_connect_rejected() {
        let (client_io, server_io, _) = setup_duplex_test_server();
        let (done_tx, done_rx) = oneshot::channel();

        tokio::spawn(async move {
            let sock = server_io;
            let mut h2 = h2::server::handshake(sock).await.unwrap();

            let (req, mut respond) = h2.accept().await.unwrap().unwrap();
            tokio::spawn(async move {
                poll_fn(|cx| h2.poll_closed(cx)).await.unwrap();
            });
            assert_eq!(req.method(), Method::CONNECT);

            let res = Response::builder().status(400).body(()).unwrap();
            let mut send_stream = respond.send_response(res, false).unwrap();
            send_stream
                .send_data("No bread for you!".into(), true)
                .unwrap();
            done_rx.await.unwrap();
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake::<_, Empty<Bytes>>(io)
            .await
            .expect("http handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        let req = Request::connect("localhost").body(Empty::new()).unwrap();
        let res = client.send_request(req).await.expect("send_request");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(res.extensions().get::<OnUpgrade>().is_none());

        let mut body = String::new();
        concat(res.into_body())
            .await
            .unwrap()
            .reader()
            .read_to_string(&mut body)
            .unwrap();
        assert_eq!(body, "No bread for you!");

        done_tx.send(()).unwrap();
    }

    #[tokio::test]
    async fn test_body_panics() {
        let (client_io, server_io, _) = setup_duplex_test_server();

        // spawn a server that reads but doesn't write
        tokio::spawn(async move {
            let sock = server_io;
            drain_til_eof(sock).await.expect("server read");
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http1::Builder::new()
            .handshake(io)
            .await
            .expect("handshake");

        tokio::spawn(async move {
            conn.await.expect("client conn shouldn't error");
        });

        let req = Request::post("/a")
            .body(http_body_util::BodyExt::map_frame::<_, bytes::Bytes>(
                http_body_util::Full::<bytes::Bytes>::from("baguette"),
                |_| panic!("oopsie"),
            ))
            .unwrap();

        let error = client.send_request(req).await.unwrap_err();

        assert!(error.is_user());
    }

    async fn drain_til_eof<T: tokio::io::AsyncRead + Unpin>(mut sock: T) -> io::Result<()> {
        let mut buf = [0u8; 1024];
        loop {
            let n = sock.read(&mut buf).await?;
            if n == 0 {
                // socket closed, lets go!
                return Ok(());
            }
        }
    }

    struct DebugStream {
        tcp: TokioIo<TcpStream>,
        shutdown_called: bool,
    }

    impl hyper::rt::Write for DebugStream {
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), io::Error>> {
            self.shutdown_called = true;
            Pin::new(&mut self.tcp).poll_shutdown(cx)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), io::Error>> {
            Pin::new(&mut self.tcp).poll_flush(cx)
        }

        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<Result<usize, io::Error>> {
            Pin::new(&mut self.tcp).poll_write(cx, buf)
        }
    }

    impl hyper::rt::Read for DebugStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: hyper::rt::ReadBufCursor<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.tcp).poll_read(cx, buf)
        }
    }

    struct CountingStream {
        tcp: TokioIo<TcpStream>,
        flush_count: Arc<AtomicUsize>,
    }

    impl hyper::rt::Write for CountingStream {
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), io::Error>> {
            Pin::new(&mut self.tcp).poll_shutdown(cx)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), io::Error>> {
            self.flush_count.fetch_add(1, Ordering::Relaxed);
            Pin::new(&mut self.tcp).poll_flush(cx)
        }

        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<Result<usize, io::Error>> {
            Pin::new(&mut self.tcp).poll_write(cx, buf)
        }
    }

    impl hyper::rt::Read for CountingStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: hyper::rt::ReadBufCursor<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.tcp).poll_read(cx, buf)
        }
    }

    // https://github.com/hyperium/hyper/issues/4085
    #[tokio::test]
    async fn http1_half_closed_peer_with_open_request_body_does_not_spin() {
        let (listener, addr) = setup_tk_test_server().await;
        let (headers_seen_tx, headers_seen_rx) = oneshot::channel();

        tokio::spawn(async move {
            let mut sock = listener.accept().await.unwrap().0;
            let mut buf = [0; 1024];
            let mut received = Vec::new();

            loop {
                let n = sock.read(&mut buf).await.expect("server read request");
                assert_ne!(n, 0, "client closed before sending request headers");
                received.extend_from_slice(&buf[..n]);

                if received.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }

            headers_seen_tx.send(()).unwrap();
            sock.shutdown().await.expect("server half-close write");
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let flush_count = Arc::new(AtomicUsize::new(0));
        let io = CountingStream {
            tcp: tcp_connect(&addr).await.unwrap(),
            flush_count: flush_count.clone(),
        };
        let (mut client, conn) = conn::http1::Builder::new()
            .handshake::<_, StreamBody<mpsc::Receiver<Result<Frame<Bytes>, io::Error>>>>(io)
            .await
            .expect("handshake");

        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let (_tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(0);
        let req = Request::post("/a").body(StreamBody::new(rx)).unwrap();
        let response_task = tokio::spawn(async move {
            let _ = client.send_request(req).await;
        });

        headers_seen_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let flushes = flush_count.load(Ordering::Relaxed);
        assert!(
            flushes < 100,
            "client spun after peer half-close with open request body: poll_flush={flushes}",
        );

        response_task.abort();
        conn_task.abort();
    }

    // https://github.com/hyperium/hyper/issues/4040
    #[tokio::test]
    async fn h2_pipe_task_cancelled_on_response_future_drop() {
        let (client_io, server_io, _) = setup_duplex_test_server();
        let (rst_tx, rst_rx) = oneshot::channel::<bool>();

        tokio::spawn(async move {
            let mut builder = h2::server::Builder::new();
            builder.initial_window_size(0);
            let mut h2 = builder.handshake::<_, Bytes>(server_io).await.unwrap();
            let (req, _respond) = h2.accept().await.unwrap().unwrap();
            tokio::spawn(async move {
                let _ = poll_fn(|cx| h2.poll_closed(cx)).await;
            });

            let mut body = req.into_body();
            let got_rst = tokio::time::timeout(Duration::from_secs(2), body.data())
                .await
                .map_or(false, |frame| matches!(frame, Some(Err(_)) | None));
            let _ = rst_tx.send(got_rst);
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake(io)
            .await
            .expect("http handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::post("http://localhost/")
            .body(Full::new(Bytes::from(vec![b'x'; 50])))
            .unwrap();
        let res = tokio::time::timeout(Duration::from_millis(5), client.send_request(req)).await;
        assert!(res.is_err(), "should timeout waiting for response");

        let got_rst = rst_rx.await.expect("server task should complete");
        assert!(got_rst, "server should receive RST_STREAM");
    }

    // https://github.com/hyperium/hyper/issues/4003
    //
    // With the adaptive window, a BDP window size update that comes while the
    // client's SETTINGS still waits for an ACK must not close the connection.
    // The window size is sent once the server acknowledges the SETTINGS.
    #[tokio::test]
    async fn h2_adaptive_window_update_while_settings_pending() {
        const FRAME_HEADERS: u8 = 0x1;
        const FRAME_SETTINGS: u8 = 0x4;
        const FRAME_PING: u8 = 0x6;
        const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;

        fn frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
            let mut buf = Vec::with_capacity(9 + payload.len());
            buf.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
            buf.push(kind);
            buf.push(flags);
            buf.extend_from_slice(&stream_id.to_be_bytes());
            buf.extend_from_slice(payload);
            buf
        }

        fn data(len: usize, end_stream: bool) -> Vec<u8> {
            frame(0x0, end_stream as u8, 1, &vec![b'x'; len])
        }

        async fn read_frame(io: &mut DuplexStream) -> (u8, u8, Vec<u8>) {
            let mut head = [0; 9];
            io.read_exact(&mut head).await.unwrap();
            let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
            let mut payload = vec![0; len];
            io.read_exact(&mut payload).await.unwrap();
            (head[3], head[4], payload)
        }

        let (client_io, mut server_io, _) = setup_duplex_test_server();
        let (window_tx, window_rx) = oneshot::channel::<u32>();

        tokio::spawn(async move {
            let mut preface = [0; 24];
            server_io.read_exact(&mut preface).await.unwrap();
            server_io
                .write_all(&frame(FRAME_SETTINGS, 0, 0, &[]))
                .await
                .unwrap();

            // The client's SETTINGS is not acknowledged until the body is sent
            loop {
                let (kind, flags, payload) = read_frame(&mut server_io).await;
                if kind == FRAME_HEADERS {
                    // HEADERS with END_HEADERS and `:status: 200`
                    let mut out = frame(FRAME_HEADERS, 0x4, 1, &[0x88]);
                    out.extend(data(1000, false));
                    server_io.write_all(&out).await.unwrap();
                } else if kind == FRAME_PING && flags == 0 {
                    // The BDP ping: send most of the window before the PING ACK,
                    // so the client asks for a larger window
                    let mut out = Vec::new();
                    for _ in 0..3 {
                        out.extend(data(16_000, false));
                    }
                    server_io.write_all(&out).await.unwrap();
                    // The client counts the bytes as the body is read
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    server_io
                        .write_all(&frame(FRAME_PING, 0x1, 0, &payload))
                        .await
                        .unwrap();
                    break;
                }
            }

            // The client handles the PING ACK while its SETTINGS is still pending
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut out = frame(FRAME_SETTINGS, 0x1, 0, &[]);
            out.extend(data(3, true));
            server_io.write_all(&out).await.unwrap();
            let window = loop {
                let (kind, flags, payload) = read_frame(&mut server_io).await;
                if kind != FRAME_SETTINGS || flags != 0 {
                    continue;
                }
                let window = payload.chunks(6).find_map(|setting| {
                    let id = u16::from_be_bytes([setting[0], setting[1]]);
                    (id == SETTINGS_INITIAL_WINDOW_SIZE).then(|| {
                        u32::from_be_bytes([setting[2], setting[3], setting[4], setting[5]])
                    })
                });
                if let Some(window) = window {
                    break window;
                }
            };
            let _ = window_tx.send(window);
            // Keep the connection open while the test reads the window size
            future::pending::<()>().await;
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .timer(TokioTimer)
            .adaptive_window(true)
            .handshake::<_, Empty<Bytes>>(io)
            .await
            .expect("http handshake");
        tokio::spawn(async move {
            conn.await.expect("client conn");
        });

        let req = Request::builder()
            .uri("http://localhost/")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let res = client.send_request(req).await.expect("send_request");
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(body.len(), 49_003);

        let window = tokio::time::timeout(Duration::from_secs(5), window_rx)
            .await
            .expect("window size update timed out")
            .expect("server task");
        assert!(window > 65_535, "window size {window}");
    }

    // An idle `PipeToSendStream` must not reserve any connection-level flow
    // control capacity speculatively. If it does, a first stream that has
    // filled the connection window will pin the remaining byte(s), and no
    // second stream can make progress when talking to a peer that only emits
    // `WINDOW_UPDATE` after its receive window is fully exhausted.
    #[tokio::test]
    async fn h2_idle_stream_does_not_pin_connection_window() {
        use std::sync::{Arc, Mutex};

        // The HTTP/2 spec fixes the initial connection-level window at 65535
        // (RFC 9113 section 6.9.2), and it can only be increased via
        // WINDOW_UPDATE. Stream A therefore sends 65534 bytes to leave exactly
        // one byte of connection window for stream B.
        const STREAM_A_LEN: usize = 65534;

        let (client_io, server_io, _) = setup_duplex_test_server();
        let (stream_a_full_tx, stream_a_full_rx) = oneshot::channel::<()>();
        let (stream_b_got_tx, stream_b_got_rx) = oneshot::channel::<usize>();

        // Raw h2 server that never calls `release_capacity`, so no
        // connection-level WINDOW_UPDATE is ever sent — mimicking peers that
        // only emit WINDOW_UPDATE after their receive window is fully
        // exhausted. The main server task accepts streams in a loop so the
        // h2 codec is driven continuously; each stream is dispatched to a
        // spawned handler that reads the body without ever releasing
        // capacity.
        //
        // The `stream_a_done` channel keeps stream A's server-side request
        // alive until the test is done. Dropping the recv side of stream A
        // would let h2 auto-release its in-flight recv capacity and emit a
        // WINDOW_UPDATE, which would hide the bug.
        let (stream_a_done_tx, stream_a_done_rx) = oneshot::channel::<()>();
        let stream_a_full_tx = Arc::new(Mutex::new(Some(stream_a_full_tx)));
        let stream_b_got_tx = Arc::new(Mutex::new(Some(stream_b_got_tx)));
        let stream_a_done_rx = Arc::new(Mutex::new(Some(stream_a_done_rx)));
        tokio::spawn(async move {
            let mut h2 = h2::server::handshake(server_io).await.unwrap();
            let mut seen = 0u32;
            while let Some(result) = h2.accept().await {
                let (req, mut respond) = result.unwrap();
                seen += 1;
                let which = seen;
                let stream_a_full_tx = stream_a_full_tx.clone();
                let stream_b_got_tx = stream_b_got_tx.clone();
                let stream_a_done_rx = stream_a_done_rx.clone();
                tokio::spawn(async move {
                    let mut body = req.into_body();
                    if which == 1 {
                        // Stream A: drain the burst of body data without ever
                        // releasing recv capacity, then park on the done
                        // channel to hold on to the recv stream.
                        let mut received = 0usize;
                        while received < STREAM_A_LEN {
                            let frame = match body.data().await {
                                Some(Ok(f)) => f,
                                _ => return,
                            };
                            received += frame.len();
                            // Intentionally do NOT call release_capacity.
                        }
                        if let Some(tx) = stream_a_full_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        // Keep the recv stream alive so that dropping it
                        // cannot auto-release connection-level recv capacity
                        // and emit a WINDOW_UPDATE mid-test.
                        let done = stream_a_done_rx.lock().unwrap().take();
                        if let Some(done) = done {
                            let _ = done.await;
                        }
                        // Keep `body` in scope until here.
                        drop(body);
                    } else {
                        // Stream B: record the first data frame and respond.
                        let mut received = 0usize;
                        if let Some(Ok(frame)) = body.data().await {
                            received += frame.len();
                        }
                        if let Some(tx) = stream_b_got_tx.lock().unwrap().take() {
                            let _ = tx.send(received);
                        }
                        let mut send = respond.send_response(Response::new(()), false).unwrap();
                        let _ = send.send_data(Bytes::from_static(b"ok"), true);
                    }
                });
            }
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake::<_, BoxBody<Bytes, Box<dyn Error + Send + Sync>>>(io)
            .await
            .expect("http handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        // Request A: streaming body that sends STREAM_A_LEN bytes and then
        // stays open, waiting for more data. This fills the advertised
        // connection-level window down to one byte remaining.
        let (mut tx_a, rx_a) =
            mpsc::channel::<Result<Frame<Bytes>, Box<dyn Error + Send + Sync>>>(4);
        let body_a: BoxBody<Bytes, Box<dyn Error + Send + Sync>> =
            BodyExt::boxed(StreamBody::new(rx_a));
        let req_a = Request::post("http://localhost/a").body(body_a).unwrap();
        let mut client_a = client.clone();
        let a_handle = tokio::spawn(async move { client_a.send_request(req_a).await });

        // Push stream A's body in 16 KiB chunks to match the default h2
        // `SETTINGS_MAX_FRAME_SIZE`.
        use futures_util::SinkExt;
        let mut remaining = STREAM_A_LEN;
        while remaining > 0 {
            let take = remaining.min(16_384);
            let bytes = Bytes::from(vec![b'A'; take]);
            tx_a.send(Ok(Frame::data(bytes)))
                .await
                .expect("stream A channel send");
            remaining -= take;
        }

        // Wait for the server to confirm it received the full body on stream
        // A, which means the connection window is now down to its last byte.
        tokio::time::timeout(Duration::from_secs(5), stream_a_full_rx)
            .await
            .expect("server should receive full stream A body in time")
            .expect("stream_a_full_rx");

        // Give the client's `PipeToSendStream` for stream A a moment to park
        // itself waiting for more body frames, which (with the bug) would
        // speculatively reserve the last byte of connection-level capacity.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        // Request B: one byte of body. With the bug in `PipeToSendStream`,
        // stream A pins the last byte of connection window via a speculative
        // reserve, so stream B can never ship its data frame.
        let body_b: BoxBody<Bytes, Box<dyn Error + Send + Sync>> = BodyExt::boxed(
            http_body_util::Full::new(Bytes::from_static(b"b"))
                .map_err(|never: std::convert::Infallible| match never {}),
        );
        let req_b = Request::post("http://localhost/b").body(body_b).unwrap();
        let b_fut = client.send_request(req_b);

        let received_b = tokio::time::timeout(Duration::from_secs(5), stream_b_got_rx)
            .await
            .expect("stream B must reach the server even while stream A is idle")
            .expect("stream_b_got_rx");
        assert_eq!(
            received_b, 1,
            "stream B should deliver its single body byte"
        );

        // Drive request B to completion so we don't leak the future.
        let _ = tokio::time::timeout(Duration::from_secs(5), b_fut).await;

        // Close stream A cleanly: first release the server-side handler so
        // it drops the recv stream, then drop the body sender.
        let _ = stream_a_done_tx.send(());
        drop(tx_a);
        let _ = tokio::time::timeout(Duration::from_secs(5), a_handle).await;
    }

    // https://github.com/hyperium/hyper/issues/4003, for HTTP/2 CONNECT
    //
    // Like `h2_idle_stream_does_not_pin_connection_window`, but the idle
    // stream is the send side of an `Upgraded` tunnel. It must not reserve
    // connection-level flow control capacity while it has nothing to write.
    #[tokio::test]
    async fn h2_idle_upgraded_does_not_pin_connection_window() {
        // One byte short of the initial connection-level window.
        const STREAM_A_LEN: usize = 65534;

        let (client_io, server_io, _) = setup_duplex_test_server();
        let (stream_a_full_tx, stream_a_full_rx) = oneshot::channel::<()>();
        let (stream_a_done_tx, stream_a_done_rx) = oneshot::channel::<()>();
        let (stream_b_got_tx, stream_b_got_rx) = oneshot::channel::<usize>();

        // Raw h2 server that never calls `release_capacity`, so it never
        // sends a connection-level WINDOW_UPDATE.
        tokio::spawn(async move {
            let mut h2 = h2::server::handshake(server_io).await.unwrap();
            let mut stream_a_full_tx = Some(stream_a_full_tx);
            let mut stream_a_done_rx = Some(stream_a_done_rx);
            let mut stream_b_got_tx = Some(stream_b_got_tx);
            while let Some(result) = h2.accept().await {
                let (req, mut respond) = result.unwrap();
                if req.method() == Method::CONNECT {
                    let full_tx = stream_a_full_tx.take().unwrap();
                    let done_rx = stream_a_done_rx.take().unwrap();
                    tokio::spawn(async move {
                        let _send = respond.send_response(Response::new(()), false).unwrap();
                        let mut body = req.into_body();
                        let mut received = 0usize;
                        while received < STREAM_A_LEN {
                            match body.data().await {
                                Some(Ok(frame)) => received += frame.len(),
                                _ => return,
                            }
                        }
                        let _ = full_tx.send(());
                        // Hold on to the recv stream, dropping it would release
                        // its capacity and send a WINDOW_UPDATE.
                        let _ = done_rx.await;
                        drop(body);
                    });
                } else {
                    let got_tx = stream_b_got_tx.take().unwrap();
                    tokio::spawn(async move {
                        let mut body = req.into_body();
                        let mut received = 0usize;
                        if let Some(Ok(frame)) = body.data().await {
                            received += frame.len();
                        }
                        let _ = got_tx.send(received);
                        let mut send = respond.send_response(Response::new(()), false).unwrap();
                        let _ = send.send_data(Bytes::from_static(b"ok"), true);
                    });
                }
            }
        });

        let io = TokioIo::new(client_io);
        let (mut client, conn) = conn::http2::Builder::new(TokioExecutor)
            .handshake::<_, Full<Bytes>>(io)
            .await
            .expect("http handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        // Stream A: a tunnel that writes STREAM_A_LEN bytes and then stays
        // open, leaving one byte of connection window.
        let req_a = Request::connect("localhost")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let res_a = client.send_request(req_a).await.expect("send_request A");
        assert_eq!(res_a.status(), StatusCode::OK);
        let mut upgraded = TokioIo::new(hyper::upgrade::on(res_a).await.unwrap());
        upgraded
            .write_all(&vec![b'A'; STREAM_A_LEN])
            .await
            .expect("write to tunnel");

        tokio::time::timeout(Duration::from_secs(5), stream_a_full_rx)
            .await
            .expect("server should receive all of stream A in time")
            .expect("stream_a_full_rx");

        // Let the tunnel's send task park waiting for more writes.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        // Stream B: one byte of body, which needs the last byte of window.
        let req_b = Request::post("http://localhost/b")
            .body(Full::new(Bytes::from_static(b"b")))
            .unwrap();
        let b_fut = client.send_request(req_b);

        let received_b = tokio::time::timeout(Duration::from_secs(5), stream_b_got_rx)
            .await
            .expect("stream B must reach the server even while the tunnel is idle")
            .expect("stream_b_got_rx");
        assert_eq!(
            received_b, 1,
            "stream B should deliver its single body byte"
        );

        let _ = tokio::time::timeout(Duration::from_secs(5), b_fut).await;

        let _ = stream_a_done_tx.send(());
        drop(upgraded);
    }
}

trait FutureHyperExt: TryFuture {
    fn expect(self, msg: &'static str) -> Pin<Box<dyn Future<Output = Self::Ok>>>;
}

impl<F> FutureHyperExt for F
where
    F: TryFuture + 'static,
    F::Error: std::fmt::Debug,
{
    fn expect(self, msg: &'static str) -> Pin<Box<dyn Future<Output = Self::Ok>>> {
        Box::pin(
            self.inspect_err(move |e| panic!("expect: {}; error={:?}", msg, e))
                .map(Result::unwrap),
        )
    }
}
