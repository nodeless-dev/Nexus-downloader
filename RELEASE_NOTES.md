Correctif 1.0.2 : restauration des mécanismes de téléchargement du projet initial.

- Huit connexions HTTP/1.1 distinctes par fichier, au lieu de quatre.
- Sonde `Range: bytes=0-0` pour utiliser les plages sans dépendre de l'en-tête `Accept-Ranges` d'une requête HEAD.
- Résolution NXM depuis la page Nexus authentifiée avant le repli sur le cookie et l'API.
- Conservation des erreurs HTTP utiles, sans afficher les cookies ou les clés de téléchargement.
- Logs du nombre de connexions actives et des replis sur un flux.

Image : `ghcr.io/nodeless-dev/nexus-downloader:1.0.2`.
Le fichier joint `compose.yaml` conserve `8000:8000`, `./config` et `./downloads`, sans `.env`.

Le débit réel n'a pas été mesuré : aucune suppression d'un plafond Nexus n'est garantie.
Le client conserve la vérification TLS mais ne reproduit pas l'empreinte TLS Chrome de `curl_cffi`.
