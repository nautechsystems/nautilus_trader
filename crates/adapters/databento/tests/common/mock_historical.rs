// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Minimal HTTP mock server for Databento Historical API integration tests.

use ahash::AHashMap;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

pub(crate) async fn read_http_headers(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.unwrap());
    }

    String::from_utf8(bytes).unwrap()
}

pub(crate) async fn read_post_form_fields(
    stream: &mut BufReader<TcpStream>,
) -> AHashMap<String, String> {
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /v0/timeseries.get_range HTTP/1.1\r\n");

    let mut content_length = None;

    loop {
        line.clear();
        stream.read_line(&mut line).await.unwrap();

        if line == "\r\n" {
            break;
        }

        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = Some(value.trim().parse::<usize>().unwrap());
        }
    }

    let mut request = vec![0; content_length.unwrap()];
    stream.read_exact(&mut request).await.unwrap();
    let body = String::from_utf8(request).unwrap();
    body.split('&')
        .map(|field| {
            let (k, v) = field.split_once('=').unwrap();
            (k.to_owned(), v.to_owned())
        })
        .collect()
}

pub(crate) async fn write_http_response(
    stream: &mut (impl AsyncWrite + Unpin),
    status: &str,
    body: &[u8],
) {
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    stream.write_all(headers.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.shutdown().await.unwrap();
}

pub(crate) async fn serve_dbn_response(listener: TcpListener, body: Vec<u8>) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let _ = read_http_headers(&mut stream).await;
    write_http_response(&mut stream, "200 OK", &body).await;
}

pub(crate) async fn serve_dbn_responses(listener: TcpListener, bodies: Vec<Vec<u8>>) {
    for body in bodies {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_headers(&mut stream).await;
        write_http_response(&mut stream, "200 OK", &body).await;
    }
}

pub(crate) async fn serve_historical_post(
    listener: TcpListener,
    body: Vec<u8>,
) -> AHashMap<String, String> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let fields = read_post_form_fields(&mut stream).await;
    write_http_response(&mut stream, "200 OK", &body).await;
    fields
}

pub(crate) async fn serve_historical_posts(
    listener: TcpListener,
    responses: Vec<(&'static str, Vec<u8>)>,
) -> Vec<AHashMap<String, String>> {
    let mut requests = Vec::with_capacity(responses.len());

    for (status, body) in responses {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let fields = read_post_form_fields(&mut stream).await;
        write_http_response(&mut stream, status, &body).await;
        requests.push(fields);
    }

    requests
}
