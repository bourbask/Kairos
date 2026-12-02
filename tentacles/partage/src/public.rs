//! Écouteur réservé au serveur web du site partagé : échange d'un jeton contre une
//! session (`POST /cle`), contrôle d'une session (`GET /verifier`) et page d'invitation
//! (`/inviter`) pour les sessions autorisées à inviter. Aucune réponse ne dit pourquoi
//! une demande est refusée ; rien n'est journalisé.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};

use serde::Deserialize;
use serde_json::json;

use crate::store::{Invite, MAX_INVITATIONS, Store, Ts};
use crate::tools::clean_optional_label;

/// Cookie de session : `__Host-` impose `Secure`, `Path=/` et l'absence de `Domain`.
pub const COOKIE: &str = "__Host-acces";
/// En-tête qui porte le jeton, posé par la page d'entrée du site.
pub const KEY_HEADER: &str = "x-partage-cle";

#[derive(Clone)]
pub struct PublicState {
    pub store: Arc<Store>,
    pub session_ttl: Ts,
    /// Appareils qu'un même lien peut ouvrir.
    pub max_devices: i64,
    /// Adresse publique du site, sans `/` final : base des liens et origine attendue.
    pub site: String,
    /// Fenêtre d'ouverture d'un lien.
    pub link_ttl: Ts,
    /// Niveaux d'invitation autorisés : un lien de niveau inférieur peut inviter.
    pub levels: i64,
    pub now: fn() -> Ts,
}

const PAGE: &str = include_str!("inviter.html");
const SCRIPT: &str = include_str!("inviter.js");

/// La limite de débit est posée par le serveur web, par client : ici, tous les appels
/// arrivent de la même adresse.
pub fn router(state: PublicState) -> Router {
    Router::new()
        .route("/cle", post(redeem))
        .route("/verifier", get(verify))
        .route("/inviter", get(invite_page).post(invite_create))
        .route("/inviter/app.js", get(invite_script))
        .route("/inviter/liste", get(invite_list))
        .route("/inviter/revoquer", post(invite_revoke))
        .layer(DefaultBodyLimit::max(1024))
        .with_state(state)
}

fn status(code: StatusCode) -> Response {
    (code, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

async fn redeem(State(s): State<PublicState>, headers: HeaderMap) -> Response {
    let token = headers.get(KEY_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default();
    match s.store.redeem(token, (s.now)(), s.session_ttl, s.max_devices) {
        Ok(Some(session)) => {
            let cookie = format!("{COOKIE}={session}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax", s.session_ttl);
            let mut r = status(StatusCode::NO_CONTENT);
            // Valeur hexadécimale émise ici : toujours un en-tête valide.
            r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).expect("cookie hexadécimal"));
            r
        }
        _ => status(StatusCode::NOT_FOUND),
    }
}

/// Valeur du cookie de session, s'il est présent.
fn session_of(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| kv.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

async fn verify(State(s): State<PublicState>, headers: HeaderMap) -> Response {
    let ok = session_of(&headers).is_some_and(|v| s.store.verify(v, (s.now)()).unwrap_or(false));
    status(if ok { StatusCode::NO_CONTENT } else { StatusCode::UNAUTHORIZED })
}

/// Schéma et hôte d'une adresse, forme de l'en-tête `Origin`.
fn origin_of(url: &str) -> &str {
    let rest = url.strip_prefix("https://").unwrap_or(url);
    &url[..url.len() - rest.len() + rest.find('/').unwrap_or(rest.len())]
}

/// Session et lien d'un visiteur autorisé à inviter. Une écriture exige en plus une
/// requête de même origine en JSON : un formulaire tiers ne peut ni l'un ni l'autre.
fn inviter<'h>(s: &PublicState, headers: &'h HeaderMap, write: bool) -> Option<(&'h str, i64)> {
    if write {
        let same_origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some(origin_of(&s.site));
        let json = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/json"));
        if !same_origin || !json {
            return None;
        }
    }
    let session = session_of(headers)?;
    let (id, niveau) = s.store.session_link(session, (s.now)()).ok()??;
    (niveau < s.levels).then_some((session, id))
}

/// Page servie avec une politique qui n'admet que son propre script et interdit l'encadrement.
fn page(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; \
                 frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
            ),
        ],
        body,
    )
        .into_response()
}

fn json_reply(code: StatusCode, v: serde_json::Value) -> Response {
    let mut r = (code, Json(v)).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn invite_page(State(s): State<PublicState>, headers: HeaderMap) -> Response {
    match inviter(&s, &headers, false) {
        Some(_) => page(PAGE, "text/html; charset=utf-8"),
        None => status(StatusCode::NOT_FOUND),
    }
}

async fn invite_script(State(s): State<PublicState>, headers: HeaderMap) -> Response {
    match inviter(&s, &headers, false) {
        Some(_) => page(SCRIPT, "text/javascript; charset=utf-8"),
        None => status(StatusCode::NOT_FOUND),
    }
}

async fn invite_list(State(s): State<PublicState>, headers: HeaderMap) -> Response {
    let Some((_, id)) = inviter(&s, &headers, false) else {
        return status(StatusCode::NOT_FOUND);
    };
    let now = (s.now)();
    let (Ok(Some(me)), Ok(kids)) = (s.store.get(id), s.store.children(id)) else {
        return status(StatusCode::NOT_FOUND);
    };
    let list: Vec<_> = kids
        .iter()
        .filter(|k| k.visible(now))
        .map(|k| {
            json!({"id": k.id, "libelle": k.libelle, "ouverte": k.ouvert_le.is_some(), "appareils": k.appareils(now),
                   "actif": k.actif(now), "revoquee": k.revoque, "expire_le": k.expire_le})
        })
        .collect();
    json_reply(StatusCode::OK, json!({"restantes": (MAX_INVITATIONS - me.invitations).max(0), "max": MAX_INVITATIONS, "invitations": list}))
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(default)]
    libelle: String,
}

async fn invite_create(State(s): State<PublicState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some((session, _)) = inviter(&s, &headers, true) else {
        return status(StatusCode::NOT_FOUND);
    };
    // Texte d'erreur non renvoyé : il pourrait citer le contenu reçu.
    let Some(label) = serde_json::from_slice::<CreateBody>(&body).ok().and_then(|b| clean_optional_label(&b.libelle).ok()) else {
        return status(StatusCode::BAD_REQUEST);
    };
    match s.store.invite(session, &label, (s.now)(), s.link_ttl, s.levels) {
        Ok(Invite::Done(_, token, expire)) => {
            json_reply(StatusCode::CREATED, json!({"lien": format!("{}/entrer#k={token}", s.site), "expire_le": expire}))
        }
        Ok(Invite::Quota) => status(StatusCode::CONFLICT),
        Ok(Invite::TooSoon) => status(StatusCode::TOO_MANY_REQUESTS),
        _ => status(StatusCode::NOT_FOUND),
    }
}

#[derive(Deserialize)]
struct RevokeBody {
    id: i64,
}

async fn invite_revoke(State(s): State<PublicState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some((session, _)) = inviter(&s, &headers, true) else {
        return status(StatusCode::NOT_FOUND);
    };
    let Ok(b) = serde_json::from_slice::<RevokeBody>(&body) else {
        return status(StatusCode::BAD_REQUEST);
    };
    match s.store.revoke_child(session, b.id, (s.now)()) {
        Ok(Some(_)) => status(StatusCode::NO_CONTENT),
        _ => status(StatusCode::NOT_FOUND),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const TTL: Ts = 30 * 24 * 3600;

    fn state() -> PublicState {
        PublicState {
            store: Arc::new(Store::memory().unwrap()),
            session_ttl: TTL,
            max_devices: 3,
            site: "https://site.example.org".into(),
            link_ttl: 72 * 3600,
            levels: 1,
            now: || 1_000,
        }
    }

    async fn send(s: &PublicState, method: &str, path: &str, cookie: Option<&str>, origin: Option<&str>, body: &str) -> Response {
        let mut r = Request::builder().method(method).uri(path).header("content-type", "application/json");
        if let Some(c) = cookie {
            r = r.header("cookie", c);
        }
        if let Some(o) = origin {
            r = r.header("origin", o);
        }
        router(s.clone()).oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap()
    }

    async fn body_json(r: Response) -> serde_json::Value {
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap()).unwrap()
    }

    const O: Option<&str> = Some("https://site.example.org");

    #[test]
    fn origin_is_scheme_and_host() {
        assert_eq!(origin_of("https://site.example.org"), "https://site.example.org");
        assert_eq!(origin_of("https://site.example.org:8443/a/b"), "https://site.example.org:8443");
    }

    #[tokio::test]
    async fn invite_page_only_for_inviting_sessions() {
        let s = state();
        assert_eq!(send(&s, "GET", "/inviter", None, None, "").await.status(), StatusCode::NOT_FOUND);
        let (_, tok, _) = s.store.create("a", 900, 3600).unwrap();
        let c = cookie_value(&cle(&s, Some(&tok)).await);
        let r = send(&s, "GET", "/inviter", Some(&c), None, "").await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("frame-ancestors 'none'"));
        assert_eq!(send(&s, "GET", "/inviter/app.js", Some(&c), None, "").await.status(), StatusCode::OK);

        // Création : même origine et JSON exigés.
        assert_eq!(send(&s, "POST", "/inviter", Some(&c), None, "{}").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            send(&s, "POST", "/inviter", Some(&c), Some("https://ailleurs.example.net"), "{}").await.status(),
            StatusCode::NOT_FOUND
        );
        let mut form = Request::post("/inviter").header("cookie", &c).header("origin", O.unwrap());
        form = form.header("content-type", "application/x-www-form-urlencoded");
        assert_eq!(router(s.clone()).oneshot(form.body(Body::from("libelle=x")).unwrap()).await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(
            send(&s, "POST", "/inviter", Some(&c), O, &format!(r#"{{"libelle":"{}"}}"#, "x".repeat(41))).await.status(),
            StatusCode::BAD_REQUEST
        );
        let r = send(&s, "POST", "/inviter", Some(&c), O, r#"{"libelle":" Exemple\n "}"#).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let v = body_json(r).await;
        let ctok = v["lien"].as_str().unwrap().strip_prefix("https://site.example.org/entrer#k=").unwrap().to_string();
        assert_eq!(send(&s, "POST", "/inviter", Some(&c), O, "{}").await.status(), StatusCode::TOO_MANY_REQUESTS);

        let l = body_json(send(&s, "GET", "/inviter/liste", Some(&c), None, "").await).await;
        assert_eq!((l["restantes"].as_i64(), l["invitations"][0]["libelle"].as_str()), (Some(4), Some("Exemple")));
        assert_eq!(l["invitations"][0]["ouverte"], false);

        // L'invité entre, mais ne peut pas inviter à son tour ni révoquer.
        let cc = cookie_value(&cle(&s, Some(&ctok)).await);
        assert_eq!(verifier(&s, Some(&cc)).await, StatusCode::NO_CONTENT);
        for (m, p) in [("GET", "/inviter"), ("GET", "/inviter/liste"), ("POST", "/inviter")] {
            assert_eq!(send(&s, m, p, Some(&cc), O, "{}").await.status(), StatusCode::NOT_FOUND, "{p}");
        }
        let id = l["invitations"][0]["id"].as_i64().unwrap();
        let body = format!(r#"{{"id":{id}}}"#);
        assert_eq!(send(&s, "POST", "/inviter/revoquer", Some(&cc), O, &body).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(send(&s, "POST", "/inviter/revoquer", Some(&c), None, &body).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(send(&s, "POST", "/inviter/revoquer", Some(&c), O, &body).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(verifier(&s, Some(&cc)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(verifier(&s, Some(&c)).await, StatusCode::NO_CONTENT, "le lien primaire garde son accès");
        assert_eq!(send(&s, "POST", "/inviter/revoquer", Some(&c), O, &body).await.status(), StatusCode::NOT_FOUND, "déjà révoquée");
    }

    #[tokio::test]
    async fn no_invitation_when_levels_is_zero() {
        let s = PublicState { levels: 0, ..state() };
        let (_, tok, _) = s.store.create("a", 900, 3600).unwrap();
        let c = cookie_value(&cle(&s, Some(&tok)).await);
        assert_eq!(send(&s, "GET", "/inviter", Some(&c), None, "").await.status(), StatusCode::NOT_FOUND);
    }

    async fn cle(s: &PublicState, token: Option<&str>) -> Response {
        let mut r = Request::post("/cle");
        if let Some(t) = token {
            r = r.header("X-Partage-Cle", t);
        }
        router(s.clone()).oneshot(r.body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn verifier(s: &PublicState, cookie: Option<&str>) -> StatusCode {
        let mut r = Request::get("/verifier");
        if let Some(c) = cookie {
            r = r.header("cookie", c);
        }
        router(s.clone()).oneshot(r.body(Body::empty()).unwrap()).await.unwrap().status()
    }

    fn cookie_value(r: &Response) -> String {
        let c = r.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap();
        assert!(c.starts_with("__Host-acces="));
        for attr in ["Path=/", "Max-Age=2592000", "HttpOnly", "Secure", "SameSite=Lax"] {
            assert!(c.contains(attr), "{attr}");
        }
        assert!(!c.contains("Domain"));
        c.split(';').next().unwrap().to_string()
    }

    #[tokio::test]
    async fn each_device_gets_its_cookie_until_cap_then_404() {
        let s = state();
        let (_, tok, _) = s.store.create("a", 900, 3600).unwrap();
        let mut cookies = Vec::new();
        for _ in 0..3 {
            let r = cle(&s, Some(&tok)).await;
            assert_eq!(r.status(), StatusCode::NO_CONTENT);
            cookies.push(cookie_value(&r));
        }
        cookies.dedup();
        assert_eq!(cookies.len(), 3, "une session par appareil");
        for c in &cookies {
            assert_eq!(verifier(&s, Some(&format!("autre=1; {c}"))).await, StatusCode::NO_CONTENT);
        }
        let again = cle(&s, Some(&tok)).await;
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
        assert!(again.headers().get(header::SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn bad_or_missing_token_404() {
        let s = state();
        assert_eq!(cle(&s, None).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(cle(&s, Some("abc")).await.status(), StatusCode::NOT_FOUND);
        let (_, tok, _) = s.store.create("a", 0, 10).unwrap();
        assert_eq!(cle(&s, Some(&tok)).await.status(), StatusCode::NOT_FOUND, "expiré");
    }

    #[tokio::test]
    async fn verifier_refuses_without_valid_session() {
        let s = state();
        assert_eq!(verifier(&s, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(verifier(&s, Some("__Host-acces=nope")).await, StatusCode::UNAUTHORIZED);
        let (id, tok, _) = s.store.create("a", 900, 3600).unwrap();
        let c1 = cookie_value(&cle(&s, Some(&tok)).await);
        let c2 = cookie_value(&cle(&s, Some(&tok)).await);
        s.store.revoke(id, 950).unwrap();
        assert_eq!(verifier(&s, Some(&c1)).await, StatusCode::UNAUTHORIZED);
        assert_eq!(verifier(&s, Some(&c2)).await, StatusCode::UNAUTHORIZED);
    }
}
