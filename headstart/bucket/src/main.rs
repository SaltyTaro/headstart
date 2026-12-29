//! A bucket to measure virtax against when there is none of a real store at
//! hand: virtax's own S3 store for tests, which keeps everything in memory,
//! behind virtax's own proxy, which answers as late and carries as little as
//! it is told to. It is reached by its name over TLS, as a real one is, and
//! from other hosts.
//!
//! What the proxy does can be changed while it runs, by a line on the control
//! port: `echo 'median-ms=20 p99-ms=80 reset=1000' | nc 127.0.0.1 9444`.
//! What the line does not name goes back to nothing done.

use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use virtax_bucket_harness::{Faults, Front, Latency, Proxy, Rate, Share, Upstream};
use virtax_bucket_store::{ACCESS_KEY, SECRET_KEY, Store};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// An S3 bucket in memory, as far away and as slow as it is told to be.
#[derive(Parser)]
struct Said {
    /// Where it listens.
    #[arg(long, default_value = "0.0.0.0:9443")]
    at: SocketAddr,
    /// The endpoint's name: the bucket is reached as BUCKET.NAME.
    #[arg(long, default_value = "s3.headstart.test")]
    name: String,
    #[arg(long, default_value = "pool")]
    bucket: String,
    /// Where its certificate and key are kept, made at the first start: a
    /// host that uses the bucket has to trust `certificate.pem`.
    #[arg(long, default_value = "bucket-identity")]
    identity: PathBuf,
    /// Where it takes what the proxy is to do from now on.
    #[arg(long, default_value = "127.0.0.1:9444")]
    control: SocketAddr,
    /// What the proxy does from the start, as on the control port.
    does: Vec<String>,
}

/// What the words `does` ask of the proxy: `median-ms`, `p99-ms` (four times
/// the median unless said), `connection-mib` and `all-mib` a second,
/// `slow-down` and `reset` in thousandths of the requests.
fn faults<'a>(does: impl IntoIterator<Item = &'a str>) -> Result<Faults, Failure> {
    let mut faults = Faults::default();
    let (mut median, mut p99) = (0.0, None);
    for word in does {
        let (what, value) = word
            .split_once('=')
            .ok_or_else(|| format!("{word:?} is not NAME=VALUE"))?;
        let rate = || -> Result<Option<Rate>, Failure> {
            Ok(NonZeroU64::new(value.parse()?).map(Rate::mib_per_second))
        };
        let share = || -> Result<Share, Failure> {
            Share::per_mille(value.parse()?).ok_or_else(|| "a share is at most 1000".into())
        };
        match what {
            "median-ms" => median = value.parse()?,
            "p99-ms" => p99 = Some(value.parse::<f64>()?),
            "connection-mib" => faults.per_connection = rate()?,
            "all-mib" => faults.in_all = rate()?,
            "slow-down" => faults.slow_down = share()?,
            "reset" => faults.reset = share()?,
            _ => return Err(format!("no such thing as {what}").into()),
        }
    }
    if median > 0.0 {
        faults.first_byte = Latency::Tailed {
            median: Duration::from_secs_f64(median / 1000.0),
            p99: Duration::from_secs_f64(p99.unwrap_or(median * 4.0).max(median) / 1000.0),
        };
    }
    Ok(faults)
}

fn made_once(identity: &Path, name: &str) -> Result<Arc<rustls::ServerConfig>, Failure> {
    let (certificate, key) = (identity.join("certificate.pem"), identity.join("key.pem"));
    if !certificate.exists() {
        let made = rcgen::generate_simple_self_signed(vec![name.to_owned()])?;
        std::fs::create_dir_all(identity)?;
        std::fs::write(&key, made.signing_key.serialize_pem())?;
        std::fs::write(&certificate, made.cert.pem())?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_file(&certificate)?],
                PrivateKeyDer::from_pem_file(&key)?,
            )?,
    ))
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    let said = Said::parse();
    let host = format!("{}.{}", said.bucket, said.name);
    let store = Store::new();
    let (upstream, _serving) = store.serve_named(Some(&said.name)).await?;
    let proxy = Proxy::start_at(
        said.at,
        Upstream::Plain(upstream),
        Front::Tls(made_once(&said.identity, &host)?),
        faults(said.does.iter().map(String::as_str))?,
        11,
    )
    .await?;
    println!(
        "{host} at {}, its key {ACCESS_KEY} with the secret {SECRET_KEY}, its certificate in {}",
        proxy.at(),
        said.identity.display()
    );
    let control = tokio::net::TcpListener::bind(said.control).await?;
    loop {
        let (mut socket, _) = control.accept().await?;
        let (read, mut write) = socket.split();
        let mut line = String::new();
        if BufReader::new(read).read_line(&mut line).await.is_err() {
            continue;
        }
        // Whoever only looks whether this runs says nothing, and changes nothing.
        if line.trim().is_empty() {
            continue;
        }
        let answer = match line.trim() {
            "counts" => format!("{:?}, {} objects", proxy.counts(), store.keys().len()),
            does => match faults(does.split_whitespace()) {
                Ok(faults) => {
                    proxy.set(faults);
                    format!("{faults:?}")
                }
                Err(error) => format!("not done: {error}"),
            },
        };
        let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
    }
}
