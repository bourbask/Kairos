'use strict';
const $ = (id) => document.getElementById(id);
const say = (t) => { $('etat').textContent = t; };
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text) e.textContent = text; if (cls) e.className = cls; return e; };

function call(path, body) {
  const init = { credentials: 'same-origin' };
  if (body !== undefined) Object.assign(init, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
  return fetch(path, init);
}

function state(i) {
  if (i.revoquee) return 'Révoquée';
  if (!i.ouverte) return i.actif ? "Pas encore ouverte, jusqu'au " + new Date(i.expire_le * 1000).toLocaleString() : 'Expirée sans avoir été ouverte';
  return i.appareils + ' appareil(s) connecté(s)';
}

function confirmRevoke(li, i) {
  document.querySelectorAll('.confirmer').forEach((b) => b.remove());
  const box = el('div', null, 'confirmer');
  box.append(el('p', 'Révoquer cette invitation ? ' + (i.appareils > 0 ? i.appareils + " appareil(s) perdront l'accès." : 'Le lien ne s’ouvrira plus.')));
  const yes = el('button', 'Révoquer', 'danger');
  const no = el('button', 'Annuler', 'second');
  no.type = yes.type = 'button';
  no.onclick = () => box.remove();
  yes.onclick = async () => {
    yes.disabled = true;
    const r = await call('/inviter/revoquer', { id: i.id }).catch(() => null);
    say(r && r.ok ? 'Invitation révoquée.' : 'Révocation impossible.');
    load();
  };
  const row = el('div', null, 'ligne');
  row.append(yes, no);
  box.append(row);
  li.append(box);
  no.focus();
}

async function load() {
  const r = await call('/inviter/liste').catch(() => null);
  if (!r || !r.ok) { say('Page indisponible.'); return; }
  const d = await r.json();
  $('quota').textContent = d.restantes + ' invitation(s) disponible(s) sur ' + d.max + '. Une invitation révoquée ne se récupère pas.';
  $('creer').querySelector('button').disabled = d.restantes <= 0;
  const ul = $('liste');
  ul.replaceChildren();
  if (!d.invitations.length) ul.append(el('li', 'Aucune invitation pour le moment.', 'doux'));
  for (const i of d.invitations) {
    const li = el('li');
    const head = el('div', null, 'tete');
    head.append(el('strong', i.libelle || 'Invitation'));
    if (!i.revoquee && i.actif) {
      const b = el('button', 'Révoquer', 'danger');
      b.type = 'button';
      b.onclick = () => confirmRevoke(li, i);
      head.append(b);
    }
    li.append(head, el('span', state(i), 'doux'));
    ul.append(li);
  }
}

const errors = { 400: 'Libellé refusé : 40 caractères au plus.', 409: 'Plus aucune invitation disponible.', 429: 'Patientez une minute avant d’en créer une autre.' };

$('creer').addEventListener('submit', async (e) => {
  e.preventDefault();
  const button = $('creer').querySelector('button');
  button.disabled = true;
  const r = await call('/inviter', { libelle: $('libelle').value }).catch(() => null);
  if (r && r.ok) {
    const d = await r.json();
    $('lien').value = d.lien;
    $('nouveau').hidden = false;
    $('libelle').value = '';
    say('Invitation créée.');
  } else {
    say((r && errors[r.status]) || 'Création impossible.');
  }
  load();
});

$('copier').onclick = async () => {
  try { await navigator.clipboard.writeText($('lien').value); say('Lien copié.'); } catch { $('lien').select(); }
};

load();
