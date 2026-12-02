//! Liens de partage et sessions : seules les empreintes SHA-256 des jetons et des
//! sessions sont stockées. Pendant sa fenêtre de validité, un lien s'échange contre
//! une session par appareil, dans la limite d'un plafond ; sa révocation coupe toutes
//! les sessions qui en sont issues, ainsi que les invitations qui en descendent.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

/// Instant en secondes Unix.
pub type Ts = i64;

/// Conservation des lignes après la fin de l'accès (expiration ou révocation).
pub const KEEP_SECS: Ts = 30 * 24 * 3600;

/// Au-delà, un lien du propriétaire jamais ouvert n'est plus listé.
pub const OWNER_UNOPENED_SECS: Ts = 72 * 3600;

/// Fenêtre d'échange rendue aux liens ouverts avant l'existence des sessions multiples.
pub const MIGRATED_WINDOW_SECS: Ts = 72 * 3600;

/// Appareils qu'un même lien peut ouvrir, par défaut.
pub const MAX_DEVICES: i64 = 5;

/// Invitations qu'un lien peut créer, comptées à vie : révoquer n'en rend aucune.
pub const MAX_INVITATIONS: i64 = 5;

/// Délai minimal entre deux invitations d'un même lien.
pub const INVITE_INTERVAL_SECS: Ts = 60;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 32 octets aléatoires, en hexadécimal.
pub fn new_secret() -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("source d'aléa système indisponible");
    hex(&buf)
}

/// Empreinte SHA-256 (hex), seule forme stockée.
pub fn hash(secret: &str) -> String {
    hex(&Sha256::digest(secret.as_bytes()))
}

/// Forme d'un secret émis ici : 64 caractères hexadécimaux minuscules.
pub fn well_formed(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Issue d'un renouvellement de lien.
#[derive(Debug, PartialEq, Eq)]
pub enum Renewal {
    /// Nouveau jeton en clair et fin de la nouvelle fenêtre.
    Done(String, Ts),
    Unknown,
    Revoked,
    /// Plafond d'appareils déjà atteint par les sessions ouvertes.
    Full,
}

/// Issue d'une demande d'invitation.
#[derive(Debug, PartialEq, Eq)]
pub enum Invite {
    /// Identifiant, jeton en clair et fin de la fenêtre d'ouverture.
    Done(i64, String, Ts),
    /// Session invalide ou niveau non autorisé à inviter.
    Denied,
    Quota,
    TooSoon,
}

/// Ce qu'une révocation coupe, le lien visé compris pour les appareils.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Impact {
    /// Invitations descendantes encore actives.
    pub invitations: i64,
    /// Sessions ouvertes sur le lien et ses descendants.
    pub appareils: i64,
}

/// Le lien `?1` et tous ses descendants.
const TREE: &str = "WITH RECURSIVE arbre(id) AS (SELECT ?1 UNION SELECT l.id FROM liens l JOIN arbre ON l.parent_id = arbre.id)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub id: i64,
    pub libelle: String,
    pub cree_le: Ts,
    /// Fin de la fenêtre pendant laquelle le lien peut ouvrir de nouveaux appareils.
    pub expire_le: Ts,
    /// Premier échange.
    pub ouvert_le: Option<Ts>,
    pub revoque: bool,
    /// Lien demandé par l'application pour l'accès de son propriétaire.
    pub proprietaire: bool,
    /// Lien qui a créé cette invitation.
    pub parent_id: Option<i64>,
    /// 0 pour un lien créé par le propriétaire, profondeur d'invitation sinon.
    pub niveau: i64,
    /// Invitations créées par ce lien depuis toujours.
    pub invitations: i64,
    /// Échéance de chaque session issue du lien.
    pub sessions: Vec<Ts>,
}

impl Share {
    pub fn actif(&self, now: Ts) -> bool {
        !self.revoque && (now < self.expire_le || self.appareils(now) > 0)
    }

    /// Sessions encore ouvertes.
    pub fn appareils(&self, now: Ts) -> i64 {
        if self.revoque { 0 } else { self.sessions.iter().filter(|&&e| e > now).count() as i64 }
    }

    /// Échéance de la session la plus tardive.
    pub fn acces_jusqu_au(&self) -> Option<Ts> {
        self.sessions.iter().copied().max()
    }

    /// Un lien du propriétaire ou une invitation jamais ouverts, révoqués ou trop anciens, n'encombrent pas la liste.
    pub fn visible(&self, now: Ts) -> bool {
        !((self.proprietaire || self.parent_id.is_some())
            && self.ouvert_le.is_none()
            && (self.revoque || now - self.cree_le > OWNER_UNOPENED_SECS))
    }
}

pub struct Store {
    db: Mutex<Connection>,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Store> {
        Self::init(Connection::open(path)?)
    }

    pub fn memory() -> anyhow::Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut c: Connection) -> anyhow::Result<Store> {
        // L'administration depuis l'hôte peut écrire en même temps que le service.
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        // Libellés (tiers) et empreintes purgés réellement effacés du fichier, pas seulement délistés.
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS liens (
                 id INTEGER PRIMARY KEY,
                 libelle TEXT NOT NULL,
                 jeton TEXT NOT NULL UNIQUE,
                 cree_le INTEGER NOT NULL,
                 expire_le INTEGER NOT NULL,
                 ouvert_le INTEGER,
                 revoque_le INTEGER,
                 proprietaire INTEGER NOT NULL DEFAULT 0,
                 parent_id INTEGER REFERENCES liens(id),
                 niveau INTEGER NOT NULL DEFAULT 0,
                 invitations INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS sessions (
                 id INTEGER PRIMARY KEY,
                 lien INTEGER NOT NULL REFERENCES liens(id),
                 empreinte TEXT NOT NULL UNIQUE,
                 cree_le INTEGER NOT NULL,
                 expire_le INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS sessions_lien ON sessions(lien);",
        )?;
        // Bases créées avant le marqueur : le lien du propriétaire portait ce libellé.
        if !c.prepare("SELECT 1 FROM pragma_table_info('liens') WHERE name = 'proprietaire'")?.exists([])? {
            c.execute_batch(
                "ALTER TABLE liens ADD COLUMN proprietaire INTEGER NOT NULL DEFAULT 0;
                 UPDATE liens SET proprietaire = 1 WHERE libelle = 'moi';",
            )?;
        }
        // Bases à session unique : la session part dans `sessions` et le lien retrouve sa
        // fenêtre d'échange, que la fin de session avait remplacée. Colonne vidée : rejouable.
        if c.prepare("SELECT 1 FROM pragma_table_info('liens') WHERE name = 'session'")?.exists([])? {
            let tx = c.transaction()?;
            tx.execute_batch(
                "INSERT INTO sessions (lien, empreinte, cree_le, expire_le)
                     SELECT id, session, ouvert_le, expire_le FROM liens WHERE session IS NOT NULL;",
            )?;
            tx.execute(
                "UPDATE liens SET expire_le = cree_le + ?1, session = NULL WHERE session IS NOT NULL",
                params![MIGRATED_WINDOW_SECS],
            )?;
            tx.commit()?;
        }
        // Bases antérieures aux invitations : tout lien existant est de premier niveau.
        if !c.prepare("SELECT 1 FROM pragma_table_info('liens') WHERE name = 'niveau'")?.exists([])? {
            let tx = c.transaction()?;
            tx.execute_batch(
                "ALTER TABLE liens ADD COLUMN parent_id INTEGER REFERENCES liens(id);
                 ALTER TABLE liens ADD COLUMN niveau INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE liens ADD COLUMN invitations INTEGER NOT NULL DEFAULT 0;",
            )?;
            tx.commit()?;
        }
        c.execute_batch("CREATE INDEX IF NOT EXISTS liens_parent ON liens(parent_id);")?;
        Ok(Store { db: Mutex::new(c) })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Crée un lien valable `ttl` secondes ; rend (id, jeton en clair, échéance).
    pub fn create(&self, libelle: &str, now: Ts, ttl: Ts) -> anyhow::Result<(i64, String, Ts)> {
        self.insert(libelle, now, ttl, false)
    }

    /// Lien du propriétaire : remplace ses liens précédents jamais ouverts.
    pub fn create_owner(&self, libelle: &str, now: Ts, ttl: Ts) -> anyhow::Result<(i64, String, Ts)> {
        self.insert(libelle, now, ttl, true)
    }

    fn insert(&self, libelle: &str, now: Ts, ttl: Ts, owner: bool) -> anyhow::Result<(i64, String, Ts)> {
        let token = new_secret();
        let expire = now + ttl;
        let mut db = self.db();
        let tx = db.transaction()?;
        if owner {
            tx.execute(
                "UPDATE liens SET revoque_le = ?1 WHERE proprietaire = 1 AND ouvert_le IS NULL AND revoque_le IS NULL",
                params![now],
            )?;
        }
        tx.execute(
            "INSERT INTO liens (libelle, jeton, cree_le, expire_le, proprietaire) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![libelle, hash(&token), now, expire, owner],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok((id, token, expire))
    }

    /// Échange atomique : un jeton valide, non révoqué, dans sa fenêtre et dont moins de
    /// `max_devices` sessions sont ouvertes en ouvre une de `session_ttl` secondes.
    /// Rend la session en clair.
    pub fn redeem(&self, token: &str, now: Ts, session_ttl: Ts, max_devices: i64) -> anyhow::Result<Option<String>> {
        if !well_formed(token) {
            return Ok(None);
        }
        let session = new_secret();
        let mut db = self.db();
        // Verrou d'écriture pris d'emblée : le décompte et l'insertion ne peuvent pas être
        // entrelacés avec un autre échange, même depuis une autre connexion.
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "INSERT INTO sessions (lien, empreinte, cree_le, expire_le)
             SELECT id, ?1, ?2, ?3 FROM liens
             WHERE jeton = ?4 AND revoque_le IS NULL AND expire_le > ?2
               AND (SELECT COUNT(*) FROM sessions WHERE lien = liens.id AND expire_le > ?2) < ?5",
            params![hash(&session), now, now + session_ttl, hash(token), max_devices],
        )?;
        if n != 1 {
            return Ok(None);
        }
        tx.execute("UPDATE liens SET ouvert_le = COALESCE(ouvert_le, ?1) WHERE jeton = ?2", params![now, hash(token)])?;
        tx.commit()?;
        Ok(Some(session))
    }

    /// Nouveau jeton pour un partage non révoqué : l'ancien ne s'échange plus, la fenêtre
    /// repart pour `ttl` secondes, les sessions ouvertes restent valides et comptent dans
    /// le plafond. Refusé si `max_devices` sessions sont déjà ouvertes.
    pub fn renew(&self, id: i64, now: Ts, ttl: Ts, max_devices: i64) -> anyhow::Result<Renewal> {
        let token = new_secret();
        let mut db = self.db();
        // Même verrou que l'échange : le décompte ne peut pas être doublé par un appareil entrant.
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(bool, i64)> = tx
            .query_row(
                "SELECT revoque_le IS NOT NULL, (SELECT COUNT(*) FROM sessions WHERE lien = liens.id AND expire_le > ?2)
                 FROM liens WHERE id = ?1",
                params![id, now],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let outcome = match row {
            None => Renewal::Unknown,
            Some((true, _)) => Renewal::Revoked,
            Some((_, open)) if open >= max_devices => Renewal::Full,
            Some(_) => {
                tx.execute("UPDATE liens SET jeton = ?1, expire_le = ?2 WHERE id = ?3", params![hash(&token), now + ttl, id])?;
                Renewal::Done(token, now + ttl)
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Vrai si la session existe, n'a pas expiré et que son lien n'est pas révoqué.
    pub fn verify(&self, session: &str, now: Ts) -> anyhow::Result<bool> {
        Ok(self.session_link(session, now)?.is_some())
    }

    /// Lien (id, niveau) d'une session valide.
    pub fn session_link(&self, session: &str, now: Ts) -> anyhow::Result<Option<(i64, i64)>> {
        Ok(session_link(&self.db(), session, now)?)
    }

    /// Invitation créée par le lien d'une session valide, si son niveau est inférieur à
    /// `levels`, dans la limite de [MAX_INVITATIONS] à vie et de [INVITE_INTERVAL_SECS]
    /// entre deux créations. Fenêtre d'ouverture : `ttl`, sans dépasser 72 h.
    pub fn invite(&self, session: &str, libelle: &str, now: Ts, ttl: Ts, levels: i64) -> anyhow::Result<Invite> {
        let token = new_secret();
        let mut db = self.db();
        // Verrou d'écriture d'emblée : deux demandes simultanées ne peuvent pas dépasser le quota.
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((parent, niveau)) = session_link(&tx, session, now)? else {
            return Ok(Invite::Denied);
        };
        if niveau >= levels {
            return Ok(Invite::Denied);
        }
        let (count, last): (i64, Option<Ts>) = tx.query_row(
            "SELECT invitations, (SELECT MAX(c.cree_le) FROM liens c WHERE c.parent_id = liens.id) FROM liens WHERE id = ?1",
            [parent],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if count >= MAX_INVITATIONS {
            return Ok(Invite::Quota);
        }
        // Écart absolu : une horloge qui recule ne rouvre pas le débit.
        if last.is_some_and(|t| (now - t).abs() < INVITE_INTERVAL_SECS) {
            return Ok(Invite::TooSoon);
        }
        let expire = now + ttl.min(OWNER_UNOPENED_SECS);
        tx.execute(
            "INSERT INTO liens (libelle, jeton, cree_le, expire_le, parent_id, niveau) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![libelle, hash(&token), now, expire, parent, niveau + 1],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute("UPDATE liens SET invitations = invitations + 1 WHERE id = ?1", [parent])?;
        tx.commit()?;
        Ok(Invite::Done(id, token, expire))
    }

    /// Ce que couperait la révocation du lien ; rien s'il est inconnu ou déjà révoqué.
    pub fn impact(&self, id: i64, now: Ts) -> anyhow::Result<Option<Impact>> {
        Ok(impact(&self.db(), id, now)?)
    }

    /// Révoque le lien et ses descendants ; rend ce qui a été coupé, rien si le lien est
    /// inconnu ou déjà révoqué.
    pub fn revoke(&self, id: i64, now: Ts) -> anyhow::Result<Option<Impact>> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let done = revoke_tree(&tx, id, now)?;
        tx.commit()?;
        Ok(done)
    }

    /// Révocation, par la session de son créateur, d'une invitation qu'il a créée.
    pub fn revoke_child(&self, session: &str, id: i64, now: Ts) -> anyhow::Result<Option<Impact>> {
        let mut db = self.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((parent, _)) = session_link(&tx, session, now)? else {
            return Ok(None);
        };
        let mine = tx.query_row("SELECT 1 FROM liens WHERE id = ?1 AND parent_id = ?2", [id, parent], |_| Ok(())).optional()?;
        let done = if mine.is_some() { revoke_tree(&tx, id, now)? } else { None };
        tx.commit()?;
        Ok(done)
    }

    /// Invitations créées par un lien, plus récentes d'abord.
    pub fn children(&self, parent: i64) -> anyhow::Result<Vec<Share>> {
        self.select("WHERE parent_id = ?1 ORDER BY cree_le DESC, id DESC", [parent])
    }

    pub fn get(&self, id: i64) -> anyhow::Result<Option<Share>> {
        Ok(self.select("WHERE id = ?1", params![id])?.pop())
    }

    /// Plus récents d'abord.
    pub fn list(&self) -> anyhow::Result<Vec<Share>> {
        self.select("ORDER BY cree_le DESC, id DESC", [])
    }

    fn select(&self, tail: &str, p: impl rusqlite::Params) -> anyhow::Result<Vec<Share>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT id, libelle, cree_le, expire_le, ouvert_le, revoque_le IS NOT NULL, proprietaire, parent_id, niveau, invitations
             FROM liens {tail}"
        ))?;
        let rows = st.query_map(p, |r| {
            Ok(Share {
                id: r.get(0)?,
                libelle: r.get(1)?,
                cree_le: r.get(2)?,
                expire_le: r.get(3)?,
                ouvert_le: r.get(4)?,
                revoque: r.get(5)?,
                proprietaire: r.get(6)?,
                parent_id: r.get(7)?,
                niveau: r.get(8)?,
                invitations: r.get(9)?,
                sessions: Vec::new(),
            })
        })?;
        let mut shares: Vec<Share> = rows.collect::<Result<_, _>>()?;
        let mut st = db.prepare("SELECT expire_le FROM sessions WHERE lien = ?1 ORDER BY id")?;
        for s in &mut shares {
            s.sessions = st.query_map([s.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        }
        Ok(shares)
    }

    /// Supprime les liens, et leurs sessions, dont l'accès a pris fin depuis plus de
    /// [KEEP_SECS] : révocation, ou fin de la fenêtre et de la dernière session.
    pub fn purge(&self, now: Ts) -> anyhow::Result<usize> {
        // Fin d'accès : la révocation si elle précède, sinon la plus tardive de la fenêtre et des sessions.
        const ENDED: &str = "(SELECT id FROM liens WHERE MIN(fin, COALESCE(revoque_le, fin)) < ?1)";
        let ended = ENDED.replace(
            "fin",
            "MAX(expire_le, COALESCE((SELECT MAX(s.expire_le) FROM sessions s WHERE s.lien = liens.id), expire_le))",
        );
        let mut db = self.db();
        let tx = db.transaction()?;
        // Sessions d'abord : leur retrait ne peut qu'avancer la fin d'accès, le lien reste donc visé.
        tx.execute(&format!("DELETE FROM sessions WHERE lien IN {ended}"), params![now - KEEP_SECS])?;
        // Sessions expirées depuis la période de conservation, même d'un lien encore actif (renouvelé).
        tx.execute("DELETE FROM sessions WHERE expire_le < ?1", params![now - KEEP_SECS])?;
        let n = tx.execute(&format!("DELETE FROM liens WHERE id IN {ended}"), params![now - KEEP_SECS])?;
        tx.commit()?;
        Ok(n)
    }
}

fn session_link(c: &Connection, session: &str, now: Ts) -> rusqlite::Result<Option<(i64, i64)>> {
    if !well_formed(session) {
        return Ok(None);
    }
    c.query_row(
        "SELECT l.id, l.niveau FROM sessions s JOIN liens l ON l.id = s.lien
         WHERE s.empreinte = ?1 AND l.revoque_le IS NULL AND s.expire_le > ?2",
        params![hash(session), now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

fn impact(c: &Connection, id: i64, now: Ts) -> rusqlite::Result<Option<Impact>> {
    if c.query_row("SELECT 1 FROM liens WHERE id = ?1 AND revoque_le IS NULL", [id], |_| Ok(())).optional()?.is_none() {
        return Ok(None);
    }
    let live = "EXISTS (SELECT 1 FROM sessions s WHERE s.lien = l.id AND s.expire_le > ?2)";
    let invitations = c.query_row(
        &format!(
            "{TREE} SELECT COUNT(*) FROM liens l WHERE l.id IN arbre AND l.id != ?1 AND l.revoque_le IS NULL
             AND (l.expire_le > ?2 OR {live})"
        ),
        params![id, now],
        |r| r.get(0),
    )?;
    let appareils = c.query_row(
        &format!(
            "{TREE} SELECT COUNT(*) FROM sessions s JOIN liens l ON l.id = s.lien
             WHERE l.id IN arbre AND l.revoque_le IS NULL AND s.expire_le > ?2"
        ),
        params![id, now],
        |r| r.get(0),
    )?;
    Ok(Some(Impact { invitations, appareils }))
}

fn revoke_tree(c: &Connection, id: i64, now: Ts) -> rusqlite::Result<Option<Impact>> {
    let Some(done) = impact(c, id, now)? else {
        return Ok(None);
    };
    c.execute(&format!("{TREE} UPDATE liens SET revoque_le = ?2 WHERE id IN arbre AND revoque_le IS NULL"), params![id, now])?;
    Ok(Some(done))
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: Ts = 3600;

    const M: i64 = MAX_DEVICES;
    const D: Ts = 30 * 24 * H;

    #[test]
    fn redeem_up_to_max_devices_then_refused() {
        let s = Store::memory().unwrap();
        let (_, tok, _) = s.create("a", 0, 72 * H).unwrap();
        let sess: Vec<String> = (0..M).map(|i| s.redeem(&tok, 10 + i, D, M).unwrap().expect("appareil admis")).collect();
        assert!(sess.iter().all(|x| s.verify(x, 20).unwrap()));
        assert!(s.redeem(&tok, 20, D, M).unwrap().is_none(), "appareil de trop");
        // Chaque session court depuis son propre échange.
        assert!(s.verify(&sess[0], 10 + D - 1).unwrap() && !s.verify(&sess[0], 10 + D).unwrap());
        assert!(s.verify(&sess[1], 10 + D).unwrap());
        let l = s.get(1).unwrap().unwrap();
        assert_eq!(l.ouvert_le, Some(10), "premier échange");
        assert_eq!(l.expire_le, 72 * H, "fenêtre d'échange inchangée");
        assert_eq!(l.appareils(20), M);
        assert_eq!(l.acces_jusqu_au(), Some(10 + M - 1 + D));
    }

    #[test]
    fn device_cap_holds_under_concurrency() {
        let dir = std::env::temp_dir().join(format!("partage-test-{}", new_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.db");
        let (_, tok, _) = Store::open(&path).unwrap().create("a", 0, 72 * H).unwrap();
        // Connexions distinctes : le verrou applicatif ne protège rien ici, seule la base arbitre.
        let ok: usize = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..12)
                .map(|_| {
                    let (path, tok) = (&path, &tok);
                    sc.spawn(move || Store::open(path).unwrap().redeem(tok, 1, D, M).unwrap().is_some() as usize)
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(ok as i64, M);
    }

    #[test]
    fn only_hashes_are_stored() {
        let s = Store::memory().unwrap();
        let (_, tok, _) = s.create("a", 0, H).unwrap();
        let sess = s.redeem(&tok, 1, H, M).unwrap().unwrap();
        let j: String = s.db().query_row("SELECT jeton FROM liens", [], |r| r.get(0)).unwrap();
        let se: String = s.db().query_row("SELECT empreinte FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(j, hash(&tok));
        assert_eq!(se, hash(&sess));
        assert_ne!(j, tok);
    }

    #[test]
    fn expired_link_refused() {
        let s = Store::memory().unwrap();
        let (_, tok, exp) = s.create("a", 0, 72 * H).unwrap();
        assert!(s.redeem(&tok, exp, H, M).unwrap().is_none());
    }

    #[test]
    fn unknown_or_malformed_refused() {
        let s = Store::memory().unwrap();
        assert!(s.redeem(&new_secret(), 0, H, M).unwrap().is_none());
        assert!(s.redeem("x' OR 1=1 --", 0, H, M).unwrap().is_none());
        assert!(!s.verify("", 0).unwrap());
    }

    #[test]
    fn revoke_kills_link_and_session() {
        let s = Store::memory().unwrap();
        let (a, ta, _) = s.create("a", 0, H).unwrap();
        let (b, tb, _) = s.create("b", 0, H).unwrap();
        let sess = s.redeem(&ta, 1, 10 * H, M).unwrap().unwrap();
        assert!(s.revoke(a, 2).unwrap().is_some());
        assert!(!s.verify(&sess, 3).unwrap());
        assert!(s.revoke(b, 2).unwrap().is_some());
        assert!(s.redeem(&tb, 3, H, M).unwrap().is_none());
        assert!(s.revoke(b, 4).unwrap().is_none(), "déjà révoqué");
        assert!(s.revoke(999, 4).unwrap().is_none());
    }

    #[test]
    fn session_expires() {
        let s = Store::memory().unwrap();
        let (_, t, _) = s.create("a", 0, H).unwrap();
        let sess = s.redeem(&t, 0, 10, M).unwrap().unwrap();
        assert!(s.verify(&sess, 9).unwrap());
        assert!(!s.verify(&sess, 10).unwrap());
    }

    #[test]
    fn list_newest_first_with_state() {
        let s = Store::memory().unwrap();
        let (a, ta, _) = s.create("a", 0, H).unwrap();
        s.create("b", 5, H).unwrap();
        s.redeem(&ta, 10, 100 * H, M).unwrap();
        let l = s.list().unwrap();
        assert_eq!(l.iter().map(|x| x.libelle.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        let first = s.get(a).unwrap().unwrap();
        assert_eq!(first.ouvert_le, Some(10));
        assert_eq!(first.expire_le, H);
        assert_eq!(first.appareils(11), 1);
        // Fenêtre close, session vivante : toujours actif.
        assert!(first.actif(2 * H));
        assert!(!first.actif(10 + 100 * H));
        assert_eq!(first.appareils(10 + 100 * H), 0);
        assert!(!l[0].actif(5 + H));
    }

    #[test]
    fn owner_link_replaces_unopened_owner_links() {
        let s = Store::memory().unwrap();
        let (vieux, _, _) = s.create_owner("moi", 0, 72 * H).unwrap();
        let (ouvert, t, _) = s.create_owner("moi", 1, 72 * H).unwrap();
        s.redeem(&t, 2, 100 * H, M).unwrap().unwrap();
        let (manuel, _, _) = s.create("moi", 3, 72 * H).unwrap();
        let (neuf, _, _) = s.create_owner("moi", 4, 72 * H).unwrap();
        let get = |id| s.get(id).unwrap().unwrap();
        assert!(get(vieux).revoque && get(vieux).proprietaire);
        // Session ouverte et partage saisi à la main : intacts.
        assert!(!get(ouvert).revoque && !get(manuel).revoque && !get(manuel).proprietaire);
        assert!(get(neuf).actif(5));
    }

    #[test]
    fn unopened_owner_links_hidden_after_72h_or_replaced() {
        let s = Store::memory().unwrap();
        let (a, _, _) = s.create_owner("moi", 0, 72 * H).unwrap();
        let (m, _, _) = s.create("moi", 0, 72 * H).unwrap();
        let get = |id| s.get(id).unwrap().unwrap();
        assert!(get(a).visible(72 * H - 1));
        assert!(!get(a).visible(72 * H + 1));
        assert!(get(m).visible(72 * H + 1), "partage ordinaire toujours listé");
        let (b, tb, _) = s.create_owner("moi", 10, 72 * H).unwrap();
        assert!(!get(a).visible(11), "remplacé");
        s.redeem(&tb, 12, 100 * H, M).unwrap().unwrap();
        assert!(get(b).visible(100 * H), "ouvert : listé");
    }

    #[test]
    fn migration_flags_existing_owner_links() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE liens (id INTEGER PRIMARY KEY, libelle TEXT NOT NULL, jeton TEXT NOT NULL UNIQUE,
                 cree_le INTEGER NOT NULL, expire_le INTEGER NOT NULL, ouvert_le INTEGER, session TEXT UNIQUE, revoque_le INTEGER);
             INSERT INTO liens (libelle, jeton, cree_le, expire_le) VALUES ('moi', 'j1', 0, 10), ('Exemple', 'j2', 0, 10);",
        )
        .unwrap();
        let s = Store::init(c).unwrap();
        assert!(s.get(1).unwrap().unwrap().proprietaire);
        assert!(!s.get(2).unwrap().unwrap().proprietaire);
        // Rouvrir ne refait rien.
        let s = Store::init(s.db.into_inner().unwrap()).unwrap();
        assert!(s.get(1).unwrap().unwrap().proprietaire);
    }

    #[test]
    fn migration_moves_opened_sessions_and_restores_window() {
        let c = Connection::open_in_memory().unwrap();
        let (vieille, tiers) = (new_secret(), new_secret());
        c.execute_batch(
            "CREATE TABLE liens (id INTEGER PRIMARY KEY, libelle TEXT NOT NULL, jeton TEXT NOT NULL UNIQUE,
                 cree_le INTEGER NOT NULL, expire_le INTEGER NOT NULL, ouvert_le INTEGER, session TEXT UNIQUE,
                 revoque_le INTEGER, proprietaire INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        let tok = new_secret();
        // Ouvert à 10 : l'échéance du lien avait été remplacée par la fin de session.
        c.execute(
            "INSERT INTO liens (libelle, jeton, cree_le, expire_le, ouvert_le, session) VALUES ('a', ?1, 0, ?2, 10, ?3),
                 ('b', 'j2', 0, ?4, NULL, NULL), ('c', 'j3', 0, ?5, 5, ?6)",
            params![hash(&tok), 10 + D, hash(&vieille), 72 * H, 5 + D, hash(&tiers)],
        )
        .unwrap();
        let s = Store::init(c).unwrap();
        let a = s.get(1).unwrap().unwrap();
        assert_eq!((a.expire_le, a.ouvert_le, a.acces_jusqu_au()), (72 * H, Some(10), Some(10 + D)));
        assert_eq!(s.get(2).unwrap().unwrap().expire_le, 72 * H, "jamais ouvert : intact");
        assert!(s.verify(&vieille, 20).unwrap() && s.verify(&tiers, 20).unwrap());
        assert!(!s.verify(&vieille, 10 + D).unwrap());
        // Encore dans la fenêtre, plafond de trois : deux appareils de plus, la session migrée compte.
        assert!(s.redeem(&tok, 30, D, 3).unwrap().is_some());
        assert!(s.redeem(&tok, 31, D, 3).unwrap().is_some());
        assert!(s.redeem(&tok, 32, D, 3).unwrap().is_none());
        // Rouvrir ne refait rien.
        let s = Store::init(s.db.into_inner().unwrap()).unwrap();
        let n: i64 = s.db().query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 4);
        assert!(s.verify(&vieille, 20).unwrap());
        assert_eq!(s.get(1).unwrap().unwrap().expire_le, 72 * H);
    }

    #[test]
    fn migrated_link_past_window_refuses_new_devices() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE liens (id INTEGER PRIMARY KEY, libelle TEXT NOT NULL, jeton TEXT NOT NULL UNIQUE,
                 cree_le INTEGER NOT NULL, expire_le INTEGER NOT NULL, ouvert_le INTEGER, session TEXT UNIQUE,
                 revoque_le INTEGER, proprietaire INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        let (tok, sess) = (new_secret(), new_secret());
        c.execute("INSERT INTO liens (libelle, jeton, cree_le, expire_le, ouvert_le, session) VALUES ('a', ?1, 0, ?2, 10, ?3)", params![hash(&tok), 10 + D, hash(&sess)]).unwrap();
        let s = Store::init(c).unwrap();
        assert!(s.redeem(&tok, 72 * H, D, M).unwrap().is_none());
        assert!(s.verify(&sess, 72 * H).unwrap());
        assert!(s.get(1).unwrap().unwrap().actif(72 * H));
    }

    #[test]
    fn renew_swaps_token_keeps_sessions_and_reopens_window() {
        let s = Store::memory().unwrap();
        let (id, old, _) = s.create("a", 0, 72 * H).unwrap();
        let kept: Vec<String> = (0..2).map(|i| s.redeem(&old, 10 + i, D, M).unwrap().unwrap()).collect();
        // Fenêtre close : le lien ne s'échange plus.
        assert!(s.redeem(&old, 100 * H, D, M).unwrap().is_none());
        let Renewal::Done(new, exp) = s.renew(id, 100 * H, 72 * H, M).unwrap() else { panic!("renouvellement refusé") };
        assert_ne!(new, old);
        assert_eq!(exp, 172 * H);
        assert!(s.redeem(&old, 100 * H + 1, D, M).unwrap().is_none(), "ancien jeton");
        assert!(kept.iter().all(|x| s.verify(x, 100 * H + 1).unwrap()), "sessions conservées");
        let l = s.get(id).unwrap().unwrap();
        assert_eq!((l.expire_le, l.ouvert_le, l.cree_le), (172 * H, Some(10), 0));
        // Les sessions ouvertes comptent : trois appareils de plus, pas cinq.
        for i in 0..M - 2 {
            assert!(s.redeem(&new, 100 * H + 2 + i, D, M).unwrap().is_some());
        }
        assert!(s.redeem(&new, 101 * H, D, M).unwrap().is_none(), "plafond");
        assert_eq!(s.renew(id, 101 * H, 72 * H, M).unwrap(), Renewal::Full);
        // Une session échue libère sa place.
        assert!(matches!(s.renew(id, 10 + D, 72 * H, M).unwrap(), Renewal::Done(..)));
        let hashes: i64 = s.db().query_row("SELECT COUNT(*) FROM liens WHERE jeton = ?1", [hash(&new)], |r| r.get(0)).unwrap();
        assert_eq!(hashes, 0, "le jeton précédent est remplacé à chaque renouvellement");
    }

    #[test]
    fn renew_refuses_revoked_or_unknown() {
        let s = Store::memory().unwrap();
        let (id, _, _) = s.create("a", 0, H).unwrap();
        s.revoke(id, 1).unwrap();
        assert_eq!(s.renew(id, 2, H, M).unwrap(), Renewal::Revoked);
        assert_eq!(s.renew(999, 2, H, M).unwrap(), Renewal::Unknown);
        assert!(s.get(id).unwrap().unwrap().revoque);
    }

    #[test]
    fn secure_delete_is_on() {
        let s = Store::memory().unwrap();
        let on: i64 = s.db().query_row("PRAGMA secure_delete", [], |r| r.get(0)).unwrap();
        assert_eq!(on, 1);
    }

    #[test]
    fn purge_after_keep_period() {
        let s = Store::memory().unwrap();
        s.create("expiré", 0, H).unwrap();
        let (r, _, _) = s.create("révoqué tôt", 0, 1000 * H).unwrap();
        s.revoke(r, 2 * H).unwrap();
        s.create("frais", 0, 1000 * H).unwrap();
        let (o, t, _) = s.create("ouvert", 0, H).unwrap();
        s.redeem(&t, 0, 10 * H, M).unwrap().unwrap();
        let (_, t2, _) = s.create("ouvert puis révoqué", 0, H).unwrap();
        s.redeem(&t2, 0, 10 * H, M).unwrap().unwrap();
        s.revoke(s.list().unwrap()[0].id, 3 * H).unwrap();
        assert_eq!(s.purge(H + KEEP_SECS).unwrap(), 0);
        assert_eq!(s.purge(3 * H + KEEP_SECS + 1).unwrap(), 3);
        // Conservé jusqu'à 30 jours après la fin de sa dernière session.
        assert!(s.get(o).unwrap().is_some());
        assert_eq!(s.purge(10 * H + KEEP_SECS + 1).unwrap(), 1);
        assert_eq!(s.list().unwrap().len(), 1);
        let n: i64 = s.db().query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "sessions purgées avec leur lien");
    }

    #[test]
    fn purge_old_sessions_of_live_link() {
        let s = Store::memory().unwrap();
        let (id, t, _) = s.create("renouvelé", 0, H).unwrap();
        s.redeem(&t, 0, 2 * H, M).unwrap().unwrap();
        s.renew(id, 3 * H + KEEP_SECS, 1000 * H, M).unwrap();
        s.purge(3 * H + KEEP_SECS).unwrap();
        let n: i64 = s.db().query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "session expirée depuis la période de conservation purgée, lien gardé");
        assert!(s.get(id).unwrap().is_some());
    }

    /// Lien primaire ouvert sur un appareil : (id, session).
    fn primary(s: &Store, now: Ts) -> (i64, String) {
        let (id, tok, _) = s.create("a", now, 72 * H).unwrap();
        (id, s.redeem(&tok, now, 3 * D, M).unwrap().unwrap())
    }

    fn invite(s: &Store, sess: &str, now: Ts) -> Invite {
        s.invite(sess, "", now, 72 * H, 1).unwrap()
    }

    #[test]
    fn invitation_is_a_second_level_link() {
        let s = Store::memory().unwrap();
        let (p, sess) = primary(&s, 0);
        let Invite::Done(c, tok, exp) = invite(&s, &sess, 10) else { panic!() };
        assert_eq!(exp, 10 + 72 * H);
        let child = s.get(c).unwrap().unwrap();
        assert_eq!((child.parent_id, child.niveau, child.libelle.as_str()), (Some(p), 1, ""));
        assert_eq!(s.children(p).unwrap().iter().map(|x| x.id).collect::<Vec<_>>(), [c]);
        let csess = s.redeem(&tok, 20, D, M).unwrap().unwrap();
        assert_eq!(s.session_link(&csess, 21).unwrap(), Some((c, 1)));
        // Un secondaire ne peut pas inviter ; aucun niveau autorisé : personne.
        assert_eq!(invite(&s, &csess, 2 * H), Invite::Denied);
        assert_eq!(s.invite(&sess, "", 2 * H, 72 * H, 0).unwrap(), Invite::Denied);
        assert_eq!(invite(&s, &new_secret(), 2 * H), Invite::Denied);
        assert_eq!(invite(&s, "x", 2 * H), Invite::Denied);
        // Deux niveaux autorisés : le secondaire invite, son invité non.
        let Invite::Done(g, gtok, _) = s.invite(&csess, "", 3 * H, 72 * H, 2).unwrap() else { panic!() };
        let gsess = s.redeem(&gtok, 3 * H, D, M).unwrap().unwrap();
        assert_eq!(s.get(g).unwrap().unwrap().niveau, 2);
        assert_eq!(s.invite(&gsess, "", 4 * H, 72 * H, 2).unwrap(), Invite::Denied);
    }

    #[test]
    fn invitation_quota_counts_for_life_and_is_rate_limited() {
        let s = Store::memory().unwrap();
        let (p, sess) = primary(&s, 0);
        let Invite::Done(first, ..) = invite(&s, &sess, 100) else { panic!() };
        assert_eq!(invite(&s, &sess, 100 + INVITE_INTERVAL_SECS - 1), Invite::TooSoon);
        let mut t = 100;
        for _ in 1..MAX_INVITATIONS {
            t += INVITE_INTERVAL_SECS;
            assert!(matches!(invite(&s, &sess, t), Invite::Done(..)));
        }
        // Révoquer ne rend pas de place.
        s.revoke(first, t + 1).unwrap().unwrap();
        assert_eq!(invite(&s, &sess, t + H), Invite::Quota);
        assert_eq!(s.get(p).unwrap().unwrap().invitations, MAX_INVITATIONS);
        // Le compteur survit à la purge des invitations, le lien primaire encore ouvert.
        let later = 100 * H + KEEP_SECS;
        assert_eq!(s.purge(later).unwrap(), MAX_INVITATIONS as usize);
        assert!(s.children(p).unwrap().is_empty());
        assert_eq!(invite(&s, &sess, later), Invite::Quota);
    }

    #[test]
    fn invitation_quota_holds_under_concurrency() {
        let dir = std::env::temp_dir().join(format!("partage-test-{}", new_secret()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.db");
        let (_, sess) = primary(&Store::open(&path).unwrap(), 0);
        let ok: usize = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..12)
                .map(|i| {
                    let (path, sess) = (&path, &sess);
                    // Instants espacés : seul le quota peut refuser.
                    sc.spawn(move || {
                        matches!(
                            Store::open(path).unwrap().invite(sess, "", 10 + i * INVITE_INTERVAL_SECS, 72 * H, 1).unwrap(),
                            Invite::Done(..)
                        ) as usize
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        let n: i64 =
            Store::open(&path).unwrap().db().query_row("SELECT COUNT(*) FROM liens WHERE parent_id IS NOT NULL", [], |r| r.get(0)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(ok as i64, MAX_INVITATIONS);
        assert_eq!(n, MAX_INVITATIONS);
    }

    #[test]
    fn unopened_invitation_expires_after_72h() {
        let s = Store::memory().unwrap();
        let (_, sess) = primary(&s, 0);
        // Fenêtre configurée plus longue : l'invitation reste bornée à 72 h.
        let Invite::Done(c, tok, exp) = s.invite(&sess, "", 0, 1000 * H, 1).unwrap() else { panic!() };
        assert_eq!(exp, 72 * H);
        assert!(s.get(c).unwrap().unwrap().visible(72 * H - 1));
        assert!(!s.get(c).unwrap().unwrap().visible(72 * H + 1), "jamais ouverte : plus listée");
        assert!(s.redeem(&tok, 72 * H, D, M).unwrap().is_none());
    }

    #[test]
    fn renew_primary_leaves_invitations_alone() {
        let s = Store::memory().unwrap();
        let (p, sess) = primary(&s, 0);
        let Invite::Done(c, tok, _) = invite(&s, &sess, 10) else { panic!() };
        let csess = s.redeem(&tok, 20, D, M).unwrap().unwrap();
        assert!(matches!(s.renew(p, 30, 72 * H, M).unwrap(), Renewal::Done(..)));
        assert!(s.verify(&csess, 40).unwrap());
        assert!(s.redeem(&tok, 40, D, M).unwrap().is_some(), "jeton de l'invitation inchangé");
        let child = s.get(c).unwrap().unwrap();
        assert_eq!((child.parent_id, child.revoque, child.expire_le), (Some(p), false, 10 + 72 * H));
    }

    #[test]
    fn revoke_primary_cascades_and_reports_impact() {
        let s = Store::memory().unwrap();
        let (p, sess) = primary(&s, 0);
        let mut kids = Vec::new();
        for i in 0..3 {
            let Invite::Done(c, tok, _) = invite(&s, &sess, 10 + i * INVITE_INTERVAL_SECS) else { panic!() };
            kids.push((c, s.redeem(&tok, 500, D, M).unwrap().unwrap()));
        }
        // Une invitation déjà révoquée et une jamais ouverte expirée ne comptent pas.
        s.revoke(kids[2].0, 600).unwrap().unwrap();
        let Invite::Done(..) = invite(&s, &sess, 700) else { panic!() };
        let other = primary(&s, 0);
        let now = 700 + 80 * H;
        let expected = Impact { invitations: 2, appareils: 3 };
        assert_eq!(s.impact(p, now).unwrap(), Some(expected));
        assert!(s.verify(&kids[0].1, now).unwrap(), "aperçu : rien de coupé");
        assert_eq!(s.revoke(p, now).unwrap(), Some(expected));
        assert!(!s.verify(&sess, now).unwrap());
        assert!(kids.iter().all(|(c, k)| !s.verify(k, now).unwrap() && s.get(*c).unwrap().unwrap().revoque));
        assert!(s.verify(&other.1, now).unwrap(), "autre lien intact");
        assert_eq!(s.impact(p, now).unwrap(), None);
        assert_eq!(s.revoke(p, now).unwrap(), None);
    }

    #[test]
    fn revoke_child_only_by_its_parent() {
        let s = Store::memory().unwrap();
        let (_, sess) = primary(&s, 0);
        let (_, stranger) = primary(&s, 0);
        let Invite::Done(c, tok, _) = invite(&s, &sess, 10) else { panic!() };
        let csess = s.redeem(&tok, 20, D, M).unwrap().unwrap();
        assert_eq!(s.revoke_child(&stranger, c, 30).unwrap(), None);
        assert_eq!(s.revoke_child(&csess, c, 30).unwrap(), None);
        assert_eq!(s.revoke_child(&sess, 1, 30).unwrap(), None, "pas son invitation");
        assert_eq!(s.revoke_child(&sess, c, 30).unwrap(), Some(Impact { invitations: 0, appareils: 1 }));
        assert!(!s.verify(&csess, 31).unwrap() && s.verify(&sess, 31).unwrap());
        assert_eq!(s.revoke_child(&sess, c, 32).unwrap(), None);
    }

    #[test]
    fn migration_adds_invitation_columns() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE liens (id INTEGER PRIMARY KEY, libelle TEXT NOT NULL, jeton TEXT NOT NULL UNIQUE,
                 cree_le INTEGER NOT NULL, expire_le INTEGER NOT NULL, ouvert_le INTEGER, revoque_le INTEGER,
                 proprietaire INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE sessions (id INTEGER PRIMARY KEY, lien INTEGER NOT NULL REFERENCES liens(id),
                 empreinte TEXT NOT NULL UNIQUE, cree_le INTEGER NOT NULL, expire_le INTEGER NOT NULL);",
        )
        .unwrap();
        let tok = new_secret();
        c.execute("INSERT INTO liens (libelle, jeton, cree_le, expire_le) VALUES ('Exemple', ?1, 0, ?2)", params![hash(&tok), 72 * H])
            .unwrap();
        let s = Store::init(c).unwrap();
        let l = s.get(1).unwrap().unwrap();
        assert_eq!((l.parent_id, l.niveau, l.invitations), (None, 0, 0));
        let sess = s.redeem(&tok, 1, D, M).unwrap().unwrap();
        assert!(matches!(invite(&s, &sess, 2), Invite::Done(..)));
        // Rouvrir ne refait rien.
        let s = Store::init(s.db.into_inner().unwrap()).unwrap();
        assert_eq!(s.get(1).unwrap().unwrap().invitations, 1);
        assert_eq!(s.get(2).unwrap().unwrap().parent_id, Some(1));
    }
}
