Backend Rust, interface React/Tailwind conservée. Usage local sans authentification.

- Image Linux amd64 sur GHCR ; Compose joint, fixé au digest de l'image publiée.
- Identifiants dans un volume privé, permissions Linux 0700/0600, valeurs masquées dans l'API.
- Deux téléchargements actifs, quatre flux par fichier, file limitée à 32 demandes.
- Vérification TLS, délais réseau, nouvelles tentatives, validation des plages et tailles.
- Fichier final publié seulement après validation ; aucun écrasement des fichiers existants.

Démarrage : télécharger `compose.release.yaml`, puis exécuter
`docker compose -f compose.release.yaml up -d` et ouvrir http://localhost:8000.

La configuration et les fichiers sont persistants ; la file d'attente et son historique
restent en mémoire. Un téléchargement interrompu doit être relancé depuis l'interface.
Le client Rust ne reproduit pas l'empreinte TLS Chrome de curl_cffi : les requêtes
par cookie peuvent être refusées par Cloudflare. Le téléchargement via l'API dépend
des permissions accordées au compte Nexus. Les bibliothèques de l'interface restent chargées depuis des CDN.
