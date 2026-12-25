use std::{io, path::PathBuf, str::FromStr};

use askama::Template;
use chrono::{TimeZone, Utc};
use idp_proto::{
    app::{GROUP_SUFFIX_ADMIN, GROUP_SUFFIX_USER, Membership},
    auth::{AccessLevel, Denied, DeniedReason},
    integration::{INTERNAL_INTEGRATION_ID, INTERNAL_INTEGRATION_NAME},
};
use jwt_simple::prelude::*;
use ml_dsa::{
    Generate, Keypair, MlDsa65, SigningKey, VerifyingKey,
    pkcs8::{DecodePrivateKey, EncodePrivateKey},
};
use rsa::{
    RsaPrivateKey,
    pkcs8::{EncodePrivateKey as RsaEncode, LineEnding},
    rand_core::OsRng,
};
use serde::Deserialize;
use serde_yaml::Value;
use snafu::{Location, OptionExt, ResultExt, Snafu};
use sqlx::types::Json;
use tokio::{fs, io::AsyncWriteExt};
use tracing::{error, info};
use transit_core::InternalError;

use crate::{
    app::{self, TokenAuthMethod},
    auth::AuthError,
    common::{self, AUTHELIA_URL, FRONTEND_URL, PgRef},
    integration,
};

mod filters {
    use std::fmt;

    use itertools::Itertools;

    use crate::common;

    #[askama::filter_fn]
    pub(crate) fn xxh64(
        value: &dyn fmt::Display,
        _: &dyn askama::Values,
    ) -> askama::Result<String> {
        Ok(common::xxh64_hex(value))
    }

    #[askama::filter_fn]
    pub(crate) fn multilined(
        value: &dyn fmt::Display,
        _: &dyn askama::Values,
        indent: usize,
    ) -> askama::Result<String> {
        Ok(value
            .to_string()
            .lines()
            .enumerate()
            .map(|(n, line)| format!("{}{line}", "  ".repeat(indent * n.min(1))))
            .join("\n"))
    }
}

#[derive(Snafu, Debug)]
pub(crate) enum AutheliaError {
    #[snafu(display("At {location}: Database error\n{source}"))]
    Db {
        source: sqlx::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Askama error\n{source}"))]
    Askama {
        source: askama::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed to open `{path:?}`\n{source}",))]
    FileOpen {
        path: PathBuf,
        source: io::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed to write to `{path:?}`\n{source}"))]
    FileWrite {
        path: PathBuf,
        source: io::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed to read authelia's yaml\n{source}"))]
    AutheliaRead {
        source: io::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed to read `{path:?}`\n{source}"))]
    FileRead {
        path: PathBuf,
        source: io::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed to parse authelia's yaml\n{source}"))]
    ConfigParse {
        source: serde_yaml::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Missing string `authentication_backend.ldap.password`"))]
    MissingConfigKey {
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed RSA generation\n{source}"))]
    RsaGen {
        source: rsa::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed RSA to PEM export\n{source}"))]
    RsaExport {
        source: rsa::pkcs8::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed ML-DSA to PEM export/import\n{source}"))]
    MlPkcs8 {
        source: ml_dsa::pkcs8::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: JWT error\n{source}"))]
    Jwt {
        source: jwt_simple::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Invalid client_id `{found}` in JWT"))]
    InvalidClientId {
        found: String,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Invalid iat `{found:?}` in JWT"))]
    InvalidIat {
        found: Option<Duration>,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("At {location}: Failed to restart authelia\n{source}"))]
    Restart {
        source: snafu::Whatever,
        #[snafu(implicit)]
        location: Location,
    },
}

pub(crate) struct AutheliaSnafu;

impl snafu::IntoError<AuthError> for AutheliaSnafu {
    type Source = AutheliaError;

    fn into_error(self, source: Self::Source) -> AuthError {
        match source {
            AutheliaError::Jwt { .. }
            | AutheliaError::InvalidClientId { .. }
            | AutheliaError::InvalidIat { .. } => Denied {
                reason: DeniedReason::Invalid,
            }
            .into(),
            _ => InternalError!(ctx(source), common::ERROR_GENERIC).into(),
        }
    }
}

#[derive(serde::Deserialize)]
struct ApplicationOidc {
    pub redirect_uris: Vec<String>,
    pub client_secret_hash: Option<String>,
    pub token_endpoint_auth_method: TokenAuthMethod,
    pub pkce: bool,
}

struct Application {
    pub slug: String,
    pub name: String,
    pub oidc: Option<Json<ApplicationOidc>>,
}

#[derive(Template)]
#[template(path = "authelia-config-template.yml")]
#[allow(non_snake_case)]
struct AutheliaConfigTemplate<'a> {
    applications: Vec<Application>,
    integration_key: String,
    rsa_private: &'a str,
    mldsa_private: &'a str,
}

async fn pem(
    path: PathBuf,
    generator: fn() -> Result<String, AutheliaError>,
) -> Result<String, AutheliaError> {
    if path.exists() && path.is_file() {
        fs::read_to_string(&path)
            .await
            .context(FileReadSnafu { path })
    } else {
        let contents = generator()?;

        fs::write(&path, contents.as_bytes())
            .await
            .context(FileWriteSnafu { path })?;

        Ok(contents.to_string())
    }
}

fn make_rsa() -> Result<String, AutheliaError> {
    let mut rng = OsRng;
    let private = RsaPrivateKey::new(&mut rng, 4096).context(RsaGenSnafu)?;

    private
        .to_pkcs8_pem(LineEnding::LF)
        .context(RsaExportSnafu)
        .map(|it| it.to_string())
}

fn make_mldsa() -> Result<String, AutheliaError> {
    let private = SigningKey::<MlDsa65>::generate();

    private
        .to_pkcs8_pem(LineEnding::LF)
        .context(MlPkcs8Snafu)
        .map(|it| it.to_string())
}

pub(crate) async fn sign_key() -> Result<SigningKey<MlDsa65>, AutheliaError> {
    let path = &*common::AUTHELIA_CONFIG_DIR;
    let mldsa = path.join("mldsa.pem");
    let pem = pem(mldsa, make_mldsa).await?;
    SigningKey::<MlDsa65>::from_pkcs8_pem(&pem).context(MlPkcs8Snafu)
}

pub(crate) async fn sign_key_rs256() -> Result<RS256KeyPair, AutheliaError> {
    let path = &*common::AUTHELIA_CONFIG_DIR;
    let rsa = path.join("rsa.pem");
    let pem = pem(rsa, make_rsa).await?;
    RS256KeyPair::from_pem(&pem).context(JwtSnafu)
}

#[allow(dead_code)]
pub(crate) async fn verify_key() -> Result<VerifyingKey<MlDsa65>, AutheliaError> {
    Ok(sign_key().await?.verifying_key())
}

pub(crate) async fn verify_key_rs256() -> Result<RS256PublicKey, AutheliaError> {
    Ok(sign_key_rs256().await?.public_key())
}

pub(crate) async fn regenerate(pg: impl PgRef) {
    #[cfg(feature = "k8s")]
    async fn restart_k8s() -> Result<(), snafu::Whatever> {
        use k8s_openapi::api::apps::v1::Deployment;
        use kube::{Api, Client};

        let client = Client::try_default()
            .await
            .whatever_context("Failed to create kubernetes client instance")?;

        let deployments: Api<Deployment> = Api::namespaced(client, &common::AUTHELIA_NAMESPACE);

        deployments
            .restart(&common::AUTHELIA_DEPLOYMENT)
            .await
            .whatever_context("Failed to restart authelia's deployment")?;

        Ok(())
    }

    #[cfg(feature = "docker")]
    async fn restart_docker() -> Result<(), snafu::Whatever> {
        use bollard::Docker;

        let docker = Docker::connect_with_socket_defaults()
            .whatever_context("Failed to connect to docker socket. Did you mount it?")?;

        docker
            .restart_container(&common::AUTHELIA_CONTAINER, None)
            .await
            .whatever_context("Failed to restart authelia's container")?;

        Ok(())
    }

    async fn restart() -> Result<(), snafu::Whatever> {
        cfg_select! {
            not(any(feature = "docker", feature = "k8s")) => {
                compile_error!("Require either `docker` or `k8s`")
            }
            all(feature = "docker", feature = "k8s") => {
                if restart_k8s().await.is_err() {
                    restart_docker().await?;
                }

                Ok(())
            }
            feature = "docker" => restart_docker().await,
            feature = "k8s" => restart_k8s().await,
        }
    }

    async fn _impl(pg: impl PgRef) -> Result<(), AutheliaError> {
        info!("Regenerating authelia's configuration");

        let applications = sqlx::query_as!(
            Application,
            r#"
            SELECT
                a.slug,
                a.name,
                JSONB_BUILD_OBJECT(
                    'redirect_uris', o.redirect_uris,
                    'client_secret_hash', o.client_secret_hash,
                    'token_endpoint_auth_method', o.token_endpoint_auth_method,
                    'pkce', o.pkce
                ) AS "oidc!: Json<ApplicationOidc>"
            FROM applications a
            JOIN applications_oidc o ON o.slug = a.slug
            "#
        )
        .fetch_all(pg.as_ref())
        .await
        .context(DbSnafu)?;

        let dir = &*common::AUTHELIA_CONFIG_DIR;
        let path = dir.join("configuration.yml");

        let rsa = pem(dir.join("rsa.pem"), make_rsa).await?;
        let mldsa = pem(dir.join("mldsa.pem"), make_mldsa).await?;

        let integration_key = if path.exists() && path.is_file() {
            let contents = fs::read_to_string(&path).await.context(AutheliaReadSnafu)?;
            let parsed = serde_yaml::from_str::<Value>(&contents).context(ConfigParseSnafu)?;

            parsed
                .get("authentication_backend")
                .context(MissingConfigKeySnafu)?
                .get("ldap")
                .context(MissingConfigKeySnafu)?
                .get("password")
                .context(MissingConfigKeySnafu)?
                .as_str()
                .context(MissingConfigKeySnafu)?
                .to_string()
        } else {
            let res = integration::create_impl(
                INTERNAL_INTEGRATION_ID.to_string(),
                INTERNAL_INTEGRATION_NAME.to_string(),
                AccessLevel::Read,
                pg.as_ref(),
            )
            .await
            .expect(
                "Failed to create internal integration (this shouldn't happen unless db issues)",
            );

            res.key.to_string()
        };

        let render = AutheliaConfigTemplate {
            applications,
            integration_key,
            rsa_private: rsa.as_str(),
            mldsa_private: mldsa.as_str(),
        }
        .render()
        .context(AskamaSnafu)?;

        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .await
            .context(FileOpenSnafu { path: path.clone() })?
            .write_all(render.as_bytes())
            .await
            .context(FileWriteSnafu { path })?;

        restart().await.context(RestartSnafu)?;

        Ok(())
    }

    if let Err(res) = _impl(pg).await {
        error!(
            "Failed to regenerate authelia's config:\n{}",
            snafu::Report::from_error(&res).to_string()
        )
    }
}

#[derive(Debug)]
pub(crate) struct AutheliaToken {
    pub(crate) uid: String,
    pub(crate) memberships: Vec<Membership>,
    pub(crate) issued: chrono::DateTime<Utc>,
}

impl AutheliaToken {
    pub(crate) async fn parse(token: impl AsRef<str>) -> Result<AutheliaToken, AuthError> {
        async fn _impl(token: impl AsRef<str>) -> Result<AutheliaToken, AutheliaError> {
            #[derive(Deserialize)]
            struct RawClaims {
                uid: String,
                #[serde(default)]
                groups: Vec<String>,
                client_id: String,
            }

            // let pk = verify_key().await?.encode();
            // let pk = MLDSA65PublicKey::from_bytes(&pk).context(JwtSnafu)?;

            let pk = verify_key_rs256().await?;

            let claims = pk
                .verify_token::<RawClaims>(token.as_ref(), None)
                .context(JwtSnafu)?;

            snafu::ensure!(
                claims.custom.client_id == common::xxh64_hex(app::DOMAIN_SLUG),
                InvalidClientIdSnafu {
                    found: claims.custom.client_id
                }
            );

            Ok(AutheliaToken {
                uid: claims.custom.uid,
                memberships: claims
                    .custom
                    .groups
                    .into_iter()
                    .filter_map(|g| Membership::from_str(g.as_str()).ok())
                    .collect(),
                issued: claims
                    .issued_at
                    .map(|t| t.as_secs() as i64)
                    .and_then(|t| Utc.timestamp_opt(t, 0).single())
                    .context(InvalidIatSnafu {
                        found: claims.issued_at,
                    })?,
            })
        }

        let res = _impl(token).await;
        if let Err(e) = &res {
            error!(
                "Failed to parse authelia JWT:\n{}",
                snafu::Report::from_error(e).to_string()
            )
        }

        res.context(AutheliaSnafu)
    }

    pub(crate) fn is_domain_admin(&self) -> bool {
        self.memberships.iter().any(Membership::is_domain_admin)
    }
}
