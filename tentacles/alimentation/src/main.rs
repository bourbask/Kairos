use std::sync::Arc;

use kairos_alimentation::{
    caldav::CalDav,
    off::Off,
    store::Store,
    tools::{FoodServer, Settings},
};
use tentacle_common::TentacleEnv;

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let env = TentacleEnv::from_env("ALIMENTATION")?;
    let store = Arc::new(Store::open(&var("ALIMENTATION_DB").unwrap_or_else(|| "/data/alimentation.db".into()))?);
    let off =
        Arc::new(Off::new(&var("ALIMENTATION_OFF_URL").unwrap_or_else(|| "https://world.openfoodfacts.org".into())));
    let tz = var("ALIMENTATION_TZ").and_then(|v| v.parse().ok()).unwrap_or(chrono_tz::Europe::Paris);
    // Les trois variables ou aucune : un agenda à moitié configuré est ignoré.
    // Absentes : le calendrier perso de l'agenda, mêmes identifiants.
    let pick = |own: &str, shared: &str| var(own).or_else(|| var(shared));
    let caldav = match (
        pick("ALIMENTATION_CALDAV_URL", "CALENDAR_URL"),
        pick("ALIMENTATION_CALDAV_USER", "CALENDAR_USERNAME"),
        pick("ALIMENTATION_CALDAV_PASS", "CALENDAR_PASSWORD"),
    ) {
        (Some(u), Some(user), Some(pass)) => Some(Arc::new(CalDav::new(&u, user, pass))),
        _ => None,
    };
    let settings = Arc::new(Settings { tz, caldav, agenda_export: var("ALIMENTATION_AGENDA_EXPORT") });
    tentacle_common::serve(env, move || FoodServer::new(store.clone(), off.clone(), settings.clone())).await
}
