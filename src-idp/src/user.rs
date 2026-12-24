use std::sync::Arc;

use common::HashKind;
use idp_proto::{
    app::Membership,
    auth::{AccessLevel, AuthenticateSelfStrict, Authentication},
    invite::InsecurePassword,
    user::*,
};
use snafu::prelude::*;
use sqlx::PgPool;
use transit_core::{InternalError, InternalErrorContext};
use transit_server::cx::TransitCx;

use crate::{
    app::{self, VerifyErrorCast},
    auth::{self, AuthErrorCast},
    common,
};

pub(crate) fn ensure_password_strength(
    password: &str,
    inputs: &[&str],
) -> Result<(), InsecurePassword> {
    let entropy = zxcvbn::zxcvbn(password, inputs);

    if entropy.score() >= zxcvbn::Score::Three {
        return Ok(());
    }

    let feedback = entropy.feedback();

    Err(InsecurePassword {
        warning: feedback
            .and_then(|f| f.warning())
            .map(|w| w.to_string())
            .unwrap_or_default(),
        suggestions: feedback
            .map(|f| f.suggestions().iter().map(ToString::to_string).collect())
            .unwrap_or_default(),
    })
}

pub(crate) async fn check_password(
    cx: TransitCx<PgPool>,
    CheckPasswordRequest {
        unknown_identity: query_unknown,
        password,
        token,
    }: CheckPasswordRequest,
) -> Result<(), CheckPasswordError> {
    let pg = Arc::clone(cx.state());

    auth::authenticate_ikey(&token, AccessLevel::Read, &pg)
        .await
        .context(AuthErrorCast::<CheckPasswordError>)?;

    let hash = sqlx::query!(
        r#"
        SELECT password_hash, hasher as "hasher: HashKind" FROM users
        WHERE
            id = $1 OR
            username = $1 OR
            email = lower($1)
        "#,
        query_unknown.trim()
    )
    .fetch_optional(&*pg)
    .await
    .context(InternalErrorContext!(via(display), common::ERROR_DB))?
    .context(NoUser)?;

    snafu::ensure!(
        common::verify(password.as_bytes(), &hash.password_hash, hash.hasher)?,
        IncorrectPassword
    );

    Ok(())
}

#[tracing::instrument(ret, err, skip(auth, cx))]
pub(crate) async fn list(
    cx: TransitCx<PgPool>,
    auth: Authentication,
) -> Result<Vec<User>, UserListError> {
    let pg = Arc::clone(cx.state());

    auth::authenticate(auth, AccessLevel::Read, &pg)
        .await
        .context(AuthErrorCast::<UserListError>)?;

    let users = sqlx::query!(
        r#"
        SELECT
            u.id,
            u.email,
            u.username,
            COALESCE(
                JSONB_AGG(
                    JSONB_BUILD_OBJECT(
                        'slug', r.application,
                        'admin', r.admin
                    )
                ),
                '[]'::jsonb
            ) AS "roles!: sqlx::types::Json<Vec<Membership>>"
        FROM users u
        LEFT JOIN roles r ON r.uid = u.id
        GROUP BY u.id;
        "#,
    )
    .fetch_all(&*pg)
    .await
    .context(InternalErrorContext!(via(display), common::ERROR_DB))?
    .into_iter()
    .map(|res| User {
        id: res.id,
        username: res.username,
        email: res.email,
        memberships: res.roles.0,
    })
    .collect();

    Ok(users)
}

#[tracing::instrument(ret, err, skip(req, cx))]
pub(crate) async fn update(
    cx: TransitCx<PgPool>,
    req: UserUpdateRequest,
) -> Result<(), UserUpdateError> {
    let pg = Arc::clone(cx.state());

    match req {
        UserUpdateRequest::UpdateOther {
            auth,
            uid,
            mut memberships,
        } => {
            let user_token = auth::authenticate(auth, AccessLevel::ReadWrite, &pg)
                .await
                .context(AuthErrorCast::<UserUpdateError>)?;

            snafu::ensure!(
                !(user_token.is_some_and(|t| t.uid == uid)
                    && !memberships.iter().any(Membership::is_domain_admin)),
                SelfDeprivilege
            );

            let (slugs, admins) = app::split_and_fix(&mut memberships);

            app::verify(slugs.as_slice(), &*pg)
                .await
                .context(VerifyErrorCast::<UserUpdateError>)?;

            let mut tx = pg
                .begin()
                .await
                .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

            match sqlx::query!(
                r#"
                UPDATE users
                SET updated_at = now()
                WHERE id = $1
                "#,
                uid,
            )
            .execute(&mut *tx)
            .await
            {
                Ok(res) if res.rows_affected() > 0 => {}
                Ok(_) => return Err(NoUser.into()),
                Err(sqlx::Error::Database(db)) if db.is_unique_violation() => match db.constraint()
                {
                    Some("users_username_key") => return Err(UsernameInUse.into()),
                    _ => return Err(EmailInUse.into()),
                },
                Err(other) => {
                    return Err(InternalError!(ctx(display other), common::ERROR_DB).into());
                }
            };

            sqlx::query!(
                r#"
                DELETE FROM roles
                WHERE uid = $1
                "#,
                uid
            )
            .execute(&mut *tx)
            .await
            .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

            sqlx::query!(
                r#"
                INSERT INTO roles (uid, application, admin)
                SELECT $1, app, admin
                FROM UNNEST($2::text[], $3::boolean[]) AS t(app, admin)
                "#,
                uid,
                slugs.as_slice(),
                admins.as_slice()
            )
            .execute(&mut *tx)
            .await
            .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

            tx.commit()
                .await
                .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

            Ok(())
        }
        UserUpdateRequest::UpdateSelf {
            auth,
            username,
            email,
            password,
        } => {
            auth::authenticate_strict(&auth, &pg)
                .await
                .context(AuthErrorCast::<UserUpdateError>)?;

            let AuthenticateSelfStrict { uid, .. } = auth;
            let email = email.map(|it| it.trim().to_lowercase());

            snafu::ensure!(
                username
                    .as_ref()
                    .is_none_or(|u| common::USERNAME_RE.is_match(u)),
                InvalidUsername
            );
            snafu::ensure!(
                email.as_ref().is_none_or(|e| common::EMAIL_RE.is_match(e)),
                InvalidEmail
            );

            let mut update_password = None;

            if let Some(pw) = password {
                let mut v = Vec::with_capacity(2);
                if let Some(u) = &username {
                    v.push(u.as_str());
                }
                if let Some(e) = &email {
                    v.push(e.as_str());
                }

                ensure_password_strength(&pw, v.as_slice())?;
                update_password = Some(common::hash(pw.as_bytes())?)
            }

            match sqlx::query!(
                r#"
                UPDATE users
                SET
                    username = COALESCE($2, username),
                    email = COALESCE($3, email),
                    password_hash = COALESCE($4, password_hash),
                    updated_at = now()
                WHERE
                    id = $1
                "#,
                uid,
                username,
                email,
                update_password
            )
            .execute(&*pg)
            .await
            {
                Ok(res) if res.rows_affected() > 0 => Ok(()),
                Ok(_) => Err(NoUser.into()),
                Err(sqlx::Error::Database(db)) if db.is_unique_violation() => match db.constraint()
                {
                    Some("users_username_key") => Err(UsernameInUse.into()),
                    _ => Err(EmailInUse.into()),
                },
                Err(other) => Err(InternalError!(ctx(display other), common::ERROR_DB).into()),
            }
        }
    }
}

#[tracing::instrument(ret, err, skip_all)]
pub(crate) async fn delete(
    cx: TransitCx<PgPool>,
    req: UserDeleteRequest,
) -> Result<(), UserDeleteError> {
    let pg = Arc::clone(cx.state());

    let uid = match req {
        UserDeleteRequest::DeleteSelf { auth } => {
            auth::authenticate_strict(&auth, &pg)
                .await
                .context(AuthErrorCast::<UserDeleteError>)?;

            auth.uid
        }
        UserDeleteRequest::DeleteOther { auth, uid } => {
            auth::authenticate(auth, AccessLevel::ReadWrite, &pg)
                .await
                .context(AuthErrorCast::<UserDeleteError>)?;

            uid
        }
    };

    let mut tx = pg
        .begin()
        .await
        .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

    sqlx::query("SELECT pg_advisory_xact_lock(42, hashtext($1))")
        .bind(app::DOMAIN_SLUG)
        .execute(&mut *tx)
        .await
        .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

    let res = sqlx::query_scalar!(
        r#"
        SELECT r.uid FROM roles r
        WHERE
            r.application = $1 AND
            r.admin
        "#,
        app::DOMAIN_SLUG
    )
    .fetch_all(&mut *tx)
    .await
    .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

    snafu::ensure!(!res.contains(&uid) || res.len() != 1, LastDomainAdmin);

    let res = sqlx::query!(
        r#"
        DELETE FROM users
        WHERE id = $1
        "#,
        uid,
    )
    .execute(&mut *tx)
    .await
    .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

    if res.rows_affected() == 0 {
        return Err(NoUser.into());
    }

    tx.commit()
        .await
        .context(InternalErrorContext!(via(display), common::ERROR_DB))?;

    Ok(())
}
