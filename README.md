# Nexus Downloader — Rust + Docker

Fork de [adamikoo/Nexus-downloader](https://github.com/adamikoo/Nexus-downloader).
Backend **Rust (Axum/Tokio)**, interface **React** simplifiée, en français.
Usage sur le réseau local, sans authentification et sans fichier `.env`.

## Démarrage

Télécharger `compose.yaml` depuis la [dernière release](https://github.com/nodeless-dev/Nexus-downloader/releases/latest), puis :

```sh
docker compose -f compose.yaml up -d
```

Ouvrir **http://localhost:8000**, enregistrer la clé API dans **Paramètres**,
puis coller l'URL d'un mod ou d'une collection. Depuis un autre appareil, utiliser
l'adresse du serveur Docker avec le port 8000. Le cookie de session est facultatif.

Le Compose reste minimal :

```yaml
services:
  nexus-downloader:
    image: ghcr.io/nodeless-dev/nexus-downloader:1.1.0
    ports:
      - "8000:8000"
    volumes:
      - ./config:/data
      - ./downloads:/downloads
    restart: unless-stopped
```

La release fournit ce Compose avec le **digest exact** de l'image publiée.
L'image est disponible pour **Linux amd64**, y compris Docker Desktop.
Le port est publié sur toutes les interfaces du serveur, sans adresse à configurer.

## Stockage

Les dossiers sont créés **à côté du Compose** :

- `./config/config.json` : clé API, cookie et paramètres.
- `./downloads` : archives téléchargées.

Le conteneur prépare les permissions, puis démarre le serveur avec l'UID/GID
**10001:10001**. Sous Linux, la configuration est protégée par les permissions
**0700** sur le dossier et **0600** sur le fichier. Les écritures sont atomiques.
Les identifiants restent en clair sur disque, accessibles à l'administrateur de
l'hôte ; ils ne sont ni dans l'image, ni servis comme fichiers web, ni renvoyés en clair à l'interface.
Protéger également les sauvegardes. Aucun chiffrement maison n'est ajouté.

Dans les paramètres, `********` conserve une valeur existante ; vider le champ
puis enregistrer la supprime. Aucun identifiant ne va dans le Compose.
Le champ **Dossier de destination** accepte un chemin interne comme `/downloads/skyrim`.
Sélectionner les fichiers, puis cliquer sur **Télécharger** pour les ajouter à la file.

Chaque tâche dispose de **Pause**, **Reprendre** et **Supprimer**. Une pause libère
une place dans la file et ferme les connexions réseau. Les morceaux reçus restent
sur disque ; la reprise redemande les plages restantes, si le serveur les accepte.
Sans prise en charge des plages, le transfert reprend depuis le début.
**Supprimer** annule la tâche et nettoie ses fichiers temporaires. **Retirer** et
**Vider les terminés** effacent seulement l'historique, sans supprimer les archives.
Les pauses ne sont pas conservées après un redémarrage du service.

Pour arrêter ou consulter les logs :

```sh
docker compose -f compose.yaml down
docker compose -f compose.yaml logs --tail=100
```

Les deux dossiers sont conservés. Pour mettre à jour, récupérer le Compose de la
nouvelle release et relancer `up -d`. Pour changer le port, modifier seulement
`8000` à gauche de `:8000` dans la ligne de publication du port.

## Fiabilité et limites

- Deux téléchargements actifs, huit connexions HTTP/1.1 par fichier, 32 demandes en cours ou en attente ; l'envoi d'une collection attend les places disponibles.
- Détection des plages avec une requête `Range: bytes=0-0`, même si le serveur ne fournit pas `Accept-Ranges` sur les réponses HEAD.
- Résolution par lien NXM signé depuis la page Nexus authentifiée, puis repli sur la méthode par cookie et l'API.
- Délais réseau, trois essais et repli sur un flux unique si les plages ne sont pas respectées.
- Vérification TLS, des plages et des tailles annoncées ; assemblage sur disque.
- Publication du fichier final seulement après validation, sans écrasement des fichiers existants.
- Mémoire bornée, arrêt SIGTERM/Ctrl+C, contrôle Docker via `/healthz`.

Les logs indiquent le nombre de connexions utilisées et les éventuels replis sur
un flux unique. La résolution NXM et les huit connexions reprennent les mécanismes
du projet initial ; elles ne garantissent pas la suppression d'une limite appliquée par Nexus au compte ou à l'adresse IP.

La configuration et les archives persistent ; la file et son historique restent
en mémoire. Relancer les téléchargements interrompus après un redémarrage.
Un arrêt forcé peut laisser des dossiers cachés `.nexus-part-*`, supprimables
lorsque le service est arrêté.

Les requêtes web par cookie utilisent **`curl_cffi` avec `impersonate="chrome124"`**,
comme le projet initial. Le backend Rust appelle cet utilitaire Python installé
dans l'image ; les cookies passent par l'entrée standard, pas par les arguments
de commande. La vérification des certificats TLS reste activée.
Nexus ou Cloudflare peuvent néanmoins refuser une session expirée. L'API peut demander
un compte Premium pour délivrer les liens. Aucun contournement ni gain de débit
n'est garanti. React et Babel restent chargés depuis des CDN : le navigateur
doit accéder à Internet et ces scripts tiers s'exécutent dans la page.

## Développement

Rust 1.99 et Docker Compose v2 :

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --locked
```

En natif : `127.0.0.1:8000`, configuration dans `./data`, archives dans `./downloads`.
Pour la résolution par cookie en natif : `python -m pip install -r requirements-browser.txt`.
Pour construire l'image localement :

```sh
docker compose -f compose.yaml -f compose.build.yaml up -d --build
```

La CI contrôle le code et démarre le conteneur. Le tag `1.0` (puis les tags `vX.Y.Z`) publie l'image
GHCR, `compose.yaml` fixé au digest et `SHA256SUMS` dans une release.
Le package GHCR doit être public pour permettre le téléchargement anonyme.
Un lancement manuel du workflow Release depuis `main` republie la version indiquée
dans Cargo.toml, met à jour son tag avec protection contre les modifications concurrentes,
et remplace le Compose de la release existante.

## Origine et licence

Projet et interface d'origine : **adamikoo / Adam Kohoutek**. L'historique Git et le
[README initial](UPSTREAM_README.md), avec ses mentions et avertissements, sont conservés.
Ce dernier est historique ; cette page décrit le fork Rust.
Le projet initial indique une licence [GPL](https://www.gnu.org/licenses/gpl-3.0.html)
sans fournir de fichier de licence ni préciser explicitement la version dans le texte.
Cette attribution est conservée. Le projet n'est pas affilié à Nexus Mods ; les
conditions d'utilisation du service continuent de s'appliquer.
