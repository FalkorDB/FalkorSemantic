//! HTTPS without a reverse proxy

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use tokio_rustls::{
    rustls::{
        crypto::aws_lc_rs,
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        server::ParsedCertificate,
        ServerConfig,
    },
    TlsAcceptor,
};

/// The PEM files with which the server proves who it is. They are read once, at the start.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    /// The certificate of the server, then those that lead to a trusted authority
    pub certificate: PathBuf,
    /// The private key of the certificate, without a password
    pub key: PathBuf,
}

impl Tls {
    pub(crate) fn acceptor(&self) -> Result<TlsAcceptor, String> {
        let error = |name: &str, path: &Path, error: &dyn std::fmt::Display| {
            format!("tls.{name} {}: {error}", path.display())
        };
        let read = |name: &str, path: &Path| {
            std::fs::read(path).map_err(|problem| error(name, path, &problem))
        };
        // The errors of the parser can have the content of the file, and so the private key.
        let invalid = |name: &str, path: &Path, expected: &str| {
            error(name, path, &format!("the file has no valid PEM {expected}"))
        };
        let no_certificate = || invalid("certificate", &self.certificate, "certificates");
        let chain = CertificateDer::pem_slice_iter(&read("certificate", &self.certificate)?)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| no_certificate())?;
        // Otherwise, only clients would find out that one after the first is damaged.
        if chain.is_empty()
            || chain
                .iter()
                .any(|one| ParsedCertificate::try_from(one).is_err())
        {
            return Err(no_certificate());
        }
        let key = PrivateKeyDer::from_pem_slice(&read("key", &self.key)?)
            .map_err(|_| invalid("key", &self.key, "private key without a password"))?;
        let mut config =
            ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|problem| format!("tls: {problem}"))?
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .map_err(|problem| {
                    format!(
                        "tls.certificate {} and tls.key {} cannot be used together: {problem}",
                        self.certificate.display(),
                        self.key.display()
                    )
                })?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rcgen::{CertifiedKey, KeyPair};
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
    };
    use tokio_rustls::{
        rustls::{pki_types::ServerName, ClientConfig, RootCertStore},
        TlsConnector,
    };

    use super::*;
    use crate::tests::{config, fake_redis, Answer, TOKEN};
    use crate::{Config, Endpoint};

    /// A certificate for `localhost` that no authority has signed, in files of a new directory
    fn certificate() -> (TempDir, Tls, CertifiedKey<KeyPair>) {
        let certified = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let tls = Tls {
            certificate: directory.path().join("cert.pem"),
            key: directory.path().join("key.pem"),
        };
        std::fs::write(&tls.certificate, certified.cert.pem()).unwrap();
        std::fs::write(&tls.key, certified.signing_key.serialize_pem()).unwrap();
        (directory, tls, certified)
    }

    /// Send a query over HTTPS, and return the whole response.
    async fn ask(stream: TcpStream, trusted: &CertificateDer<'static>) -> std::io::Result<String> {
        let mut roots = RootCertStore::empty();
        roots.add(trusted.clone()).unwrap();
        let client = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from("localhost").unwrap();
        let mut stream = TlsConnector::from(Arc::new(client))
            .connect(name, stream)
            .await?;
        let request = format!(
            "GET /datasets/one/sparql?query=ASK%7B%7D HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        Ok(response)
    }

    #[tokio::test]
    async fn queries_run_over_https() {
        let (_directory, tls, certified) = certificate();
        let (url, _, _) = fake_redis(Duration::ZERO, Answer::After(Duration::ZERO)).await;
        let mut config = config(url);
        config.tls = Some(tls);
        config.max_connections = 2;
        config.query_timeout_ms = 3000;
        let endpoint = Endpoint::new(config).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(endpoint.serve(listener, async {
            let _ = stopped.await;
        }));
        let connect = || async { TcpStream::connect(address).await.unwrap() };

        // A client that starts no handshake keeps nobody waiting, and loses its connection.
        let mut silent = connect().await;
        let started = Instant::now();
        let response = ask(connect().await, certified.cert.der()).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(response.ends_with("\r\n\r\n{}"), "{response}");
        assert!(started.elapsed() < Duration::from_millis(2500));
        let closed = tokio::time::timeout(Duration::from_secs(10), silent.read(&mut [0; 1])).await;
        assert!(matches!(closed.unwrap(), Ok(0) | Err(_)));

        // Without TLS, there is no answer, and another certificate is not trusted.
        let mut plain = connect().await;
        let request = b"GET /datasets/one/sparql?query=ASK%7B%7D HTTP/1.1\r\nHost: x\r\n\r\n";
        plain.write_all(request).await.unwrap();
        let mut answer = Vec::new();
        let _ = plain.read_to_end(&mut answer).await;
        assert!(!answer.starts_with(b"HTTP"), "{answer:?}");
        let (_other_directory, _, other) = certificate();
        ask(connect().await, other.cert.der()).await.unwrap_err();

        // A handshake that has not ended does not delay the end of the server.
        let _silent = connect().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(2000));
    }

    #[test]
    fn the_default_public_url_has_the_scheme() {
        let (_directory, tls, _) = certificate();
        let url = |tls: Option<Tls>, public_url: Option<&str>| {
            let mut config = config("redis://127.0.0.1:1/".into());
            config.tls = tls;
            config.public_url = public_url.map(Into::into);
            Endpoint::new(config).unwrap().dataset_url("one", "sparql")
        };
        assert_eq!(url(None, None), "http://127.0.0.1:8080/datasets/one/sparql");
        assert_eq!(
            url(Some(tls), None),
            "https://127.0.0.1:8080/datasets/one/sparql"
        );
        let (_directory, tls, _) = certificate();
        assert_eq!(
            url(Some(tls), Some("http://e.org/x")),
            "http://e.org/x/datasets/one/sparql"
        );
    }

    #[test]
    fn invalid_tls_files_are_errors_at_the_start() {
        let (directory, tls, certified) = certificate();
        let (_other_directory, other, _) = certificate();
        let file = |name: &str, content: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        let empty = file("empty.pem", "");
        let broken = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let broken = file("broken.pem", broken);
        // Clients need the other certificates too.
        let chain = certified.cert.pem() + &std::fs::read_to_string(&broken).unwrap();
        let broken_chain = file("chain.pem", &chain);
        let cut = certified
            .cert
            .pem()
            .replace("-----END CERTIFICATE-----", "");
        let cut = file("cut.pem", &cut);
        let missing = directory.path().join("missing.pem");
        for (certificate, key, start) in [
            (&missing, &tls.key, "tls.certificate "),
            (&empty, &tls.key, "tls.certificate "),
            (&cut, &tls.key, "tls.certificate "),
            (&broken, &tls.key, "tls.certificate "),
            (&tls.key, &tls.key, "tls.certificate "),
            (&broken_chain, &tls.key, "tls.certificate "),
            (&tls.certificate, &missing, "tls.key "),
            (&tls.certificate, &empty, "tls.key "),
            (&tls.certificate, &tls.certificate, "tls.key "),
            (&tls.certificate, &other.key, "tls.certificate "),
        ] {
            let mut config = config("redis://127.0.0.1:1/".into());
            config.tls = Some(Tls {
                certificate: certificate.clone(),
                key: key.clone(),
            });
            let error = Endpoint::new(config).err().unwrap();
            assert!(error.starts_with(start), "no error of {start}");
            let is_named = [certificate, key]
                .iter()
                .any(|path| error.contains(&*path.to_string_lossy()));
            assert!(is_named, "no path in the error of {start}");
        }
    }

    /// A key can lose its line breaks on its way through a variable or a secret store.
    #[test]
    fn errors_have_nothing_of_the_key() {
        let (directory, tls, certified) = certificate();
        let pem = certified.signing_key.serialize_pem();
        let body = pem.lines().nth(1).unwrap();
        let flat = pem.replace(['\r', '\n'], "");
        let path = directory.path().join("damaged.pem");
        for damaged in [
            flat.clone(),
            flat.clone() + "\n",
            flat.replace("-----END", "\n-----END"),
            pem.replace("-----END", "END"),
            pem.replace("PRIVATE KEY", "ENCRYPTED PRIVATE KEY"),
            pem.replacen(body, &format!("Proc-Type: 4,ENCRYPTED\n\n{body}"), 1),
        ] {
            std::fs::write(&path, &damaged).unwrap();
            for (certificate, key) in [(&tls.certificate, &path), (&path, &tls.key)] {
                let tls = Tls {
                    certificate: certificate.clone(),
                    key: key.clone(),
                };
                let error = tls.acceptor().err().unwrap();
                let bytes = format!("{:?}", &body.as_bytes()[..8]);
                let bytes = bytes.trim_matches(['[', ']']);
                assert!(!error.contains(&body[..8]), "text of the key");
                assert!(!error.contains(bytes), "bytes of the key");
                if key == &path {
                    assert!(
                        error.ends_with("private key without a password"),
                        "another error"
                    );
                }
            }
        }
    }

    #[test]
    fn incomplete_tls_settings_are_errors() {
        for (tls, expected) in [
            (r#"{ "certificate": "c.pem" }"#, "missing field `key`"),
            (r#"{ "key": "k.pem" }"#, "missing field `certificate`"),
            (
                r#"{ "certificate": "c", "key": "k", "ca": "x" }"#,
                "unknown field `ca`",
            ),
        ] {
            let config =
                format!(r#"{{ "redis_url": "redis://x/", "datasets": {{}}, "tls": {tls} }}"#);
            let error = serde_json::from_str::<Config>(&config).err().unwrap();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
