//! Verified TLS is a property of the host connection, including cancellation.

use std::io::Read;
use std::path::Path;

use openssl::error::ErrorStack;
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};
use openssl::x509::{X509, store::X509StoreBuilder};
use postgres::{CancelToken, Client, Config, Error, NoTls};
use postgres_openssl::{MakeTlsConnector, set_postgresql_alpn};

use crate::error::HostError;

const MAX_CA_BYTES: u64 = 1024 * 1024;

pub(super) enum Transport {
    Clear,
    Verified(MakeTlsConnector),
}

impl Transport {
    pub(super) fn configured(ca_file: Option<&Path>) -> Result<Self, HostError> {
        let Some(ca_file) = ca_file else {
            return Ok(Self::Clear);
        };
        let mut pem = Vec::new();
        std::fs::File::open(ca_file)
            .and_then(|file| file.take(MAX_CA_BYTES + 1).read_to_end(&mut pem))
            .map_err(|_| unavailable("the configured PostgreSQL TLS CA bundle cannot be read"))?;
        if pem.len() as u64 > MAX_CA_BYTES {
            return Err(unavailable("the PostgreSQL TLS CA bundle exceeds 1 MiB"));
        }
        let roots = X509::stack_from_pem(&pem).map_err(|_| {
            unavailable("the PostgreSQL TLS CA bundle must contain PEM certificates")
        })?;
        if roots.is_empty() {
            return Err(unavailable("the PostgreSQL TLS CA bundle is empty"));
        }

        let mut store = X509StoreBuilder::new().map_err(configuration_failed)?;
        for root in roots {
            store.add_cert(root).map_err(configuration_failed)?;
        }
        let mut context =
            SslConnector::builder(SslMethod::tls_client()).map_err(configuration_failed)?;
        // Replace the default system trust store. Only the operator's selected
        // roots may authenticate this server.
        context.set_cert_store(store.build());
        context.set_verify(SslVerifyMode::PEER);
        context
            .set_min_proto_version(Some(SslVersion::TLS1_2))
            .map_err(configuration_failed)?;
        set_postgresql_alpn(&mut context).map_err(configuration_failed)?;
        let connector = MakeTlsConnector::new(context.build());
        Ok(Self::Verified(connector))
    }

    pub(super) fn connect(&self, settings: &Config) -> Result<Client, Error> {
        match self {
            Self::Clear => settings.connect(NoTls),
            Self::Verified(connector) => settings.connect(connector.clone()),
        }
    }

    pub(super) fn cancel(&self, token: &CancelToken) -> Result<(), Error> {
        match self {
            Self::Clear => token.cancel_query(NoTls),
            Self::Verified(connector) => token.cancel_query(connector.clone()),
        }
    }
}

fn unavailable(message: &str) -> HostError {
    HostError::new("db.unavailable", message)
}

fn configuration_failed(_: ErrorStack) -> HostError {
    unavailable("the PostgreSQL TLS connector could not be configured")
}
