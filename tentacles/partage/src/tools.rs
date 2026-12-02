//! Outils `app_*` du partage : réservés à l'application, jamais proposés au moteur.

use std::sync::Arc;

use chrono::{DateTime, SecondsFormat};
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::store::{Impact, Renewal, Share, Store, Ts};

type Out = Result<String, String>;

/// Longueur maximale d'un libellé, en caractères.
pub const LABEL_MAX: usize = 40;

#[derive(Clone)]
pub struct ShareServer {
    store: Arc<Store>,
    /// Adresse du site, sans `/` final.
    site: String,
    link_ttl: Ts,
    /// Appareils qu'un même lien peut ouvrir.
    max_devices: i64,
    now: fn() -> Ts,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct CreateArgs {
    /// Libellé court du partage (qui le reçoit, ou pourquoi).
    libelle: String,
    /// Lien d'accès du propriétaire : remplace ses liens précédents jamais ouverts.
    #[serde(default)]
    proprietaire: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct IdArgs {
    /// Identifiant du partage.
    id: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct RevokeArgs {
    /// Identifiant du partage ou de l'invitation.
    id: i64,
    /// Confirme une révocation qui coupe aussi des invitations ; sans lui, seul l'impact est rendu.
    #[serde(default)]
    confirmer: bool,
}

fn rfc(t: Ts) -> String {
    DateTime::from_timestamp(t, 0).unwrap_or_default().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn json_out(v: Value) -> Out {
    serde_json::to_string(&v).map_err(|x| x.to_string())
}

/// Libellé nettoyé : caractères de contrôle retirés, espaces resserrés, longueur bornée.
pub fn clean_label(raw: &str) -> Result<String, String> {
    let s: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        return Err("Libellé vide.".into());
    }
    if s.chars().count() > LABEL_MAX {
        return Err(format!("Libellé trop long ({LABEL_MAX} caractères au plus)."));
    }
    Ok(s)
}

/// Libellé facultatif : vide accepté, sinon mêmes règles que [clean_label].
pub fn clean_optional_label(raw: &str) -> Result<String, String> {
    if raw.chars().all(|c| c.is_whitespace() || c.is_control()) { Ok(String::new()) } else { clean_label(raw) }
}

/// Nom affiché d'un partage, une invitation pouvant être sans libellé.
fn name(s: &Share) -> String {
    if s.libelle.is_empty() { format!("invitation n° {}", s.id) } else { s.libelle.clone() }
}

fn impact_text(i: Impact) -> String {
    format!("{} invitation(s) et {} appareil(s)", i.invitations, i.appareils)
}

/// `expire_le` : fin de la fenêtre d'ouverture ; `acces_jusqu_au` : fin de la dernière session.
fn share_json(s: &Share, now: Ts, max_devices: i64) -> Value {
    json!({
        "id": s.id,
        "libelle": s.libelle,
        "cree_le": rfc(s.cree_le),
        "expire_le": rfc(s.expire_le),
        "ouvert_le": s.ouvert_le.map(rfc),
        "acces_jusqu_au": s.acces_jusqu_au().map(rfc),
        "appareils": s.appareils(now),
        "max_appareils": max_devices,
        "actif": s.actif(now),
        "niveau": s.niveau,
    })
}

impl ShareServer {
    /// Lien d'ouverture : jeton dans le fragment, jamais envoyé au serveur, donc absent des journaux.
    fn link_json(&self, token: &str, expire: Ts) -> Out {
        json_out(json!({"lien": format!("{}/entrer#k={token}", self.site), "expire_le": rfc(expire)}))
    }

    pub fn new(store: Arc<Store>, site: &str, link_ttl: Ts, max_devices: i64, now: fn() -> Ts) -> Self {
        Self { store, site: site.trim_end_matches('/').to_string(), link_ttl, max_devices, now, tool_router: Self::tool_router() }
    }
}

#[tool_router]
impl ShareServer {
    #[tool(description = "Créer un lien de partage, à ouvrir sur quelques appareils (application).")]
    fn app_partage_creer(&self, Parameters(a): Parameters<CreateArgs>) -> Out {
        let label = clean_label(&a.libelle)?;
        let create = if a.proprietaire { Store::create_owner } else { Store::create };
        let (_, token, expire) = create(&self.store, &label, (self.now)(), self.link_ttl).map_err(|e| e.to_string())?;
        self.link_json(&token, expire)
    }

    #[tool(description = "Nouveau lien pour un partage non révoqué : l'ancien ne s'ouvre plus, les appareils déjà ouverts gardent l'accès (application).")]
    fn app_partage_renouveler(&self, Parameters(a): Parameters<IdArgs>) -> Out {
        match self.store.renew(a.id, (self.now)(), self.link_ttl, self.max_devices).map_err(|e| e.to_string())? {
            Renewal::Done(token, expire) => self.link_json(&token, expire),
            Renewal::Unknown => Err("Partage inconnu.".into()),
            Renewal::Revoked => Err("Ce partage est révoqué.".into()),
            Renewal::Full => Err("Tous les appareils de ce partage sont déjà utilisés.".into()),
        }
    }

    #[tool(description = "Lister les partages, les plus récents d'abord, chacun avec les invitations qui en descendent (application).")]
    fn app_partage_liste(&self) -> Out {
        let now = (self.now)();
        let list: Vec<Share> = self.store.list().map_err(|e| e.to_string())?.into_iter().filter(|s| s.visible(now)).collect();
        // Une invitation dont le parent n'est plus listé (purgé) remonte à la racine.
        let listed = |id: Option<i64>| id.is_some_and(|p| list.iter().any(|s| s.id == p));
        fn node(s: &Share, list: &[Share], now: Ts, max: i64) -> Value {
            let mut v = share_json(s, now, max);
            let kids: Vec<Value> = list.iter().filter(|c| c.parent_id == Some(s.id)).map(|c| node(c, list, now, max)).collect();
            v["invitations"] = Value::Array(kids);
            v
        }
        json_out(Value::Array(list.iter().filter(|s| !listed(s.parent_id)).map(|s| node(s, &list, now, self.max_devices)).collect()))
    }

    #[tool(
        description = "Révoquer un partage ou une invitation, ses sessions et les invitations qui en descendent. Si des invitations sont touchées, rend d'abord l'impact : rappeler avec confirmer = true (application)."
    )]
    fn app_partage_revoquer(&self, Parameters(a): Parameters<RevokeArgs>) -> Out {
        let now = (self.now)();
        let s = self.store.get(a.id).map_err(|e| e.to_string())?.ok_or("Partage inconnu.")?;
        let Some(impact) = self.store.impact(a.id, now).map_err(|e| e.to_string())? else {
            return json_out(json!({"message": format!("Déjà révoqué : {}.", name(&s))}));
        };
        if impact.invitations > 0 && !a.confirmer {
            return json_out(json!({
                "apercu": true,
                "invitations": impact.invitations,
                "appareils": impact.appareils,
                "message": format!("Révoquer {} coupe {}. Confirmer pour révoquer.", name(&s), impact_text(impact)),
            }));
        }
        match self.store.revoke(a.id, now).map_err(|e| e.to_string())? {
            Some(done) => json_out(json!({"message": format!("Accès révoqué : {} ({} coupés).", name(&s), impact_text(done))})),
            None => json_out(json!({"message": format!("Déjà révoqué : {}.", name(&s))})),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ShareServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MAX_DEVICES;

    fn server() -> ShareServer {
        ShareServer::new(Arc::new(Store::memory().unwrap()), "https://site.example.org/", 72 * 3600, MAX_DEVICES, || 1_000)
    }

    fn create(s: &ShareServer, label: &str) -> Value {
        serde_json::from_str(&s.app_partage_creer(Parameters(CreateArgs { libelle: label.into(), proprietaire: false })).unwrap()).unwrap()
    }

    #[test]
    fn tool_names_are_app_tools() {
        let names: Vec<String> = server().tool_router.list_all().into_iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names.len(), 4);
        assert!(names.iter().all(|n| n.starts_with("app_")), "{names:?}");
    }

    #[test]
    fn create_gives_fragment_link_and_deadline() {
        let s = server();
        let v = create(&s, "  Partage\n du 01/02 ");
        let link = v["lien"].as_str().unwrap();
        let token = link.strip_prefix("https://site.example.org/entrer#k=").unwrap();
        assert!(crate::store::well_formed(token));
        assert_eq!(v["expire_le"], rfc(1_000 + 72 * 3600));
        assert_eq!(s.store.list().unwrap()[0].libelle, "Partage du 01/02");
    }

    #[test]
    fn list_counts_open_devices() {
        let s = server();
        let v = create(&s, "a");
        let token = v["lien"].as_str().unwrap().rsplit("#k=").next().unwrap().to_string();
        s.store.redeem(&token, 1_000, 3600, 3).unwrap().unwrap();
        s.store.redeem(&token, 1_010, 3600, 3).unwrap().unwrap();
        let list: Value = serde_json::from_str(&s.app_partage_liste().unwrap()).unwrap();
        assert_eq!(list[0]["appareils"], 2);
        assert_eq!(list[0]["ouvert_le"], rfc(1_000));
        assert_eq!(list[0]["acces_jusqu_au"], rfc(1_010 + 3600));
        assert_eq!(list[0]["expire_le"], rfc(1_000 + 72 * 3600));
    }

    fn token(v: &Value) -> String {
        v["lien"].as_str().unwrap().rsplit("#k=").next().unwrap().to_string()
    }

    #[test]
    fn renew_gives_new_link_and_keeps_devices() {
        let s = server();
        let old = token(&create(&s, "a"));
        let sess = s.store.redeem(&old, 1_000, 3600, MAX_DEVICES).unwrap().unwrap();
        let renew = |s: &ShareServer| s.app_partage_renouveler(Parameters(IdArgs { id: 1 }));
        let v: Value = serde_json::from_str(&renew(&s).unwrap()).unwrap();
        let new = v["lien"].as_str().unwrap().strip_prefix("https://site.example.org/entrer#k=").unwrap();
        assert!(crate::store::well_formed(new) && new != old);
        assert_eq!(v["expire_le"], rfc(1_000 + 72 * 3600));
        assert!(s.store.redeem(&old, 1_001, 3600, MAX_DEVICES).unwrap().is_none());
        assert!(s.store.verify(&sess, 1_001).unwrap());
        for t in 0..MAX_DEVICES - 1 {
            s.store.redeem(new, 1_001 + t, 3600, MAX_DEVICES).unwrap().unwrap();
        }
        assert_eq!(renew(&s).unwrap_err(), "Tous les appareils de ce partage sont déjà utilisés.");
        s.app_partage_revoquer(Parameters(RevokeArgs { id: 1, confirmer: false })).unwrap();
        assert!(renew(&s).unwrap_err().contains("révoqué"));
        assert!(s.app_partage_renouveler(Parameters(IdArgs { id: 999 })).is_err());
    }

    #[test]
    fn label_rules() {
        assert!(clean_label(" \t ").is_err());
        assert!(clean_label(&"x".repeat(LABEL_MAX + 1)).is_err());
        assert_eq!(clean_label(&"é".repeat(LABEL_MAX)).unwrap().chars().count(), LABEL_MAX);
    }

    #[test]
    fn owner_flag_replaces_and_hides_previous_owner_link() {
        let s = server();
        let owner = |s: &ShareServer| s.app_partage_creer(Parameters(CreateArgs { libelle: "moi".into(), proprietaire: true })).unwrap();
        owner(&s);
        owner(&s);
        create(&s, "moi");
        let list: Value = serde_json::from_str(&s.app_partage_liste().unwrap()).unwrap();
        // Le lien remplacé disparaît ; le dernier lien du propriétaire et le partage ordinaire restent.
        assert_eq!(list.as_array().unwrap().len(), 2, "{list}");
        assert!(list.as_array().unwrap().iter().all(|l| l["actif"] == true));
    }

    #[test]
    fn list_then_revoke() {
        let s = server();
        create(&s, "a");
        let list: Value = serde_json::from_str(&s.app_partage_liste().unwrap()).unwrap();
        let first = &list[0];
        assert_eq!(first["libelle"], "a");
        assert_eq!(first["actif"], true);
        assert!(first["ouvert_le"].is_null());
        assert_eq!(first["cree_le"], rfc(1_000));
        assert_eq!((first["appareils"].as_i64(), first["max_appareils"].as_i64()), (Some(0), Some(5)));
        assert!(first["acces_jusqu_au"].is_null());
        let id = first["id"].as_i64().unwrap();
        let m: Value = serde_json::from_str(&s.app_partage_revoquer(Parameters(RevokeArgs { id, confirmer: false })).unwrap()).unwrap();
        assert!(m["message"].as_str().unwrap().contains("révoqué"));
        let list: Value = serde_json::from_str(&s.app_partage_liste().unwrap()).unwrap();
        assert_eq!(list[0]["actif"], false);
        assert!(s.app_partage_revoquer(Parameters(RevokeArgs { id: 999, confirmer: false })).is_err());
    }

    #[test]
    fn optional_label_rules() {
        assert_eq!(clean_optional_label(" \t\n").unwrap(), "");
        assert_eq!(clean_optional_label(" a\u{0}  b ").unwrap(), "a b");
        assert!(clean_optional_label(&"x".repeat(LABEL_MAX + 1)).is_err());
    }

    #[test]
    fn list_nests_invitations_and_revoke_previews_cascade() {
        let s = server();
        let tok = token(&create(&s, "a"));
        let sess = s.store.redeem(&tok, 1_000, 3600, MAX_DEVICES).unwrap().unwrap();
        let crate::store::Invite::Done(child, ctok, _) = s.store.invite(&sess, "", 1_000, 72 * 3600, 1).unwrap() else { panic!() };
        s.store.redeem(&ctok, 1_000, 3600, MAX_DEVICES).unwrap().unwrap();
        let list: Value = serde_json::from_str(&s.app_partage_liste().unwrap()).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
        assert_eq!(list[0]["invitations"][0]["id"], child);
        assert_eq!(list[0]["invitations"][0]["niveau"], 1);
        let revoke = |confirmer| -> Value {
            serde_json::from_str(&s.app_partage_revoquer(Parameters(RevokeArgs { id: 1, confirmer })).unwrap()).unwrap()
        };
        let preview = revoke(false);
        assert_eq!(
            (preview["apercu"].as_bool(), preview["invitations"].as_i64(), preview["appareils"].as_i64()),
            (Some(true), Some(1), Some(2))
        );
        assert!(s.store.verify(&sess, 1_001).unwrap(), "aperçu : rien de révoqué");
        assert!(revoke(true)["message"].as_str().unwrap().contains("révoqué"));
        assert!(!s.store.verify(&sess, 1_001).unwrap());
        // Une invitation se révoque seule, sans confirmation.
        let s = server();
        let tok = token(&create(&s, "b"));
        let sess = s.store.redeem(&tok, 1_000, 3600, MAX_DEVICES).unwrap().unwrap();
        let crate::store::Invite::Done(child, ..) = s.store.invite(&sess, "", 1_000, 72 * 3600, 1).unwrap() else { panic!() };
        let m: Value =
            serde_json::from_str(&s.app_partage_revoquer(Parameters(RevokeArgs { id: child, confirmer: false })).unwrap()).unwrap();
        assert!(m["message"].as_str().unwrap().contains("invitation n°"), "{m}");
        assert!(s.store.get(child).unwrap().unwrap().revoque);
    }
}
