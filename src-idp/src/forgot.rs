use std::sync::{Arc, LazyLock};

use hmac::{Hmac, KeyInit, Mac};
use idp_proto::{
    forgot::{
        ForgotCaptchaResponse, InvalidCaptcha, InvalidReset, ResetError, ResetRequest,
        SendEmailError, SendEmailRequest, VerifyFail,
    },
    user::InvalidEmail,
};
use lettre::{
    AsyncTransport, Message,
    message::{Mailbox, header::ContentType},
};
use serde::Deserialize;
use sha2::{Digest, Sha256, Sha512};
use snafu::prelude::*;
use sqlx::PgPool;
use transit_core::{InternalError, InternalErrorContext, TransitErrorContext};
use transit_server::cx::TransitCx;

use crate::{authelia, common, user};

#[derive(bitcode::Encode, bitcode::Decode)]
struct EmailPayload {
    uid: String,
    email: String,
    exp: i64,
    iat: i64,
}

async fn hmac() -> Result<Hmac<Sha256>, InternalError> {
    let sk = authelia::sign_key()
        .await
        .context(InternalErrorContext!(common::ERROR_GENERIC))?;

    let secret = Sha512::new()
        .chain_update(b"angad-idp::password-reset::v1$")
        .chain_update(sk.as_seed())
        .finalize();

    Ok(Hmac::<Sha256>::new(&secret))
}

#[tracing::instrument(ret, err)]
pub(crate) async fn captcha(
    _: TransitCx<PgPool>,
    _: (),
) -> Result<ForgotCaptchaResponse, InternalError> {
    Ok(ForgotCaptchaResponse {
        site_key: common::TURNSTILE_PUBLIC.to_string(),
    })
}

#[tracing::instrument(ret, err, skip(token, cx))]
pub(crate) async fn send_email(
    cx: TransitCx<PgPool>,
    SendEmailRequest { email, token }: SendEmailRequest,
) -> Result<(), SendEmailError> {
    let pg = Arc::clone(cx.state());

    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

    #[derive(Deserialize)]
    struct TurnstileResponse {
        success: bool,
    }

    let result: TurnstileResponse = CLIENT
        .post("https://challenges.cloudflare.com/turnstile/v0/siteverify")
        .json(&serde_json::json!({
            "secret": &*common::TURNSTILE_SECRET,
            "response": token,
        }))
        .send()
        .await
        .context(TransitErrorContext!(VerifyFail))?
        .error_for_status()
        .context(TransitErrorContext!(VerifyFail))?
        .json()
        .await
        .context(TransitErrorContext!(VerifyFail))?;

    snafu::ensure!(result.success, InvalidCaptcha);

    let email_parsed = common::parse_email(&email).context(TransitErrorContext!(InvalidEmail))?;

    let Some(uid) =
        sqlx::query_scalar!("SELECT id FROM users WHERE lower(email) = lower($1)", email)
            .fetch_optional(&*pg)
            .await
            .context(InternalErrorContext!(via(display), common::ERROR_DB))?
    else {
        return Ok(());
    };

    tokio::spawn(async move {
        let now = chrono::Utc::now().timestamp_millis();
        let payload = bitcode::encode(&EmailPayload {
            uid,
            email,
            exp: now + (1000 * 60 * 15), // 15m
            iat: now,
        });

        let tag = hmac().await?.chain_update(&payload).finalize().into_bytes();
        let key = hex::encode(tag) + hex::encode(&payload).as_str();

        let message = Message::builder()
            .from(Mailbox::new(None, common::SMTP_FROM.clone()))
            .to(Mailbox::new(None, email_parsed))
            .subject("Angad Account Password Reset")
            .header(ContentType::TEXT_HTML)
            .body(
                include_str!("../templates/reset-email-template.html").replace(
                    "{{reset_url}}",
                    format!("{}forgot?key={key}", *common::FRONTEND_URL).as_str(),
                ),
            )
            .context(TransitErrorContext!(InvalidEmail))?;

        common::SMTP_TRANSPORT
            .send(message)
            .await
            .context(TransitErrorContext!(InvalidEmail))?;

        Ok::<_, SendEmailError>(())
    });

    Ok(())
}

#[tracing::instrument(ret, err, skip(key, password, cx))]
pub(crate) async fn reset(
    cx: TransitCx<PgPool>,
    ResetRequest { key, password }: ResetRequest,
) -> Result<(), ResetError> {
    let pg = Arc::clone(cx.state());

    const SIZEOF_SIG_HMAC256: usize = 32;

    let bytes = hex::decode(&key).context(TransitErrorContext!(InvalidReset))?;
    snafu::ensure!(bytes.len() >= SIZEOF_SIG_HMAC256, InvalidReset);

    let tag = &bytes[..SIZEOF_SIG_HMAC256];
    let pl = &bytes[SIZEOF_SIG_HMAC256..];

    hmac()
        .await?
        .chain_update(pl)
        .verify_slice(tag)
        .context(TransitErrorContext!(InvalidReset))?;

    let pl = bitcode::decode::<EmailPayload>(pl).context(TransitErrorContext!(InvalidReset))?;
    snafu::ensure!(
        chrono::Utc::now().timestamp_millis() <= pl.exp,
        InvalidReset
    );

    user::ensure_password_strength(&password, &[&pl.uid, &pl.email])?;

    let hash = common::hash(password.as_bytes())?.to_string();

    let res = sqlx::query!(
        r#"
        UPDATE users
        SET
            password_hash = $1,
            updated_at = NOW()
        WHERE
            id = $2 AND
            updated_at < $3 AND
            lower(email) = lower($4)
        "#,
        hash,
        pl.uid,
        chrono::DateTime::from_timestamp_millis(pl.iat).context(InvalidReset)?,
        pl.email
    )
    .execute(&*pg)
    .await
    .context(InternalErrorContext!(common::ERROR_DB))?;

    snafu::ensure!(res.rows_affected() > 0, InvalidReset);

    Ok(())
}
