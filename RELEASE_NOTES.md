Nexus Downloader 1.1.0

- Interface en français simplifiée : lien Nexus, sélection des fichiers et file de téléchargement.
- Pause et reprise : conservation des morceaux reçus, fermeture des connexions et libération d'une place dans la file. Reprise des plages restantes lorsque le serveur le permet.
- Suppression d'une tâche avec nettoyage de ses fichiers temporaires ; les fichiers terminés restent sur disque.
- Filtres de la file et suppression de l'historique des tâches terminées.
- Huit connexions HTTP/1.1 distinctes, détection des plages par une vraie requête Range et résolution NXM rétablie.
- Erreurs de résolution plus précises, sans afficher les cookies ou les clés de téléchargement.
- Client Chrome restauré : les pages NXM et les requêtes de session utilisent réellement `curl_cffi` avec `impersonate="chrome124"`, comme dans le projet d'origine. Le backend reste en Rust.

Image : `ghcr.io/nodeless-dev/nexus-downloader:1.1.0`.
Le fichier joint `compose.yaml` conserve `8000:8000`, `./config` et `./downloads`, sans `.env`.

Les pauses ne survivent pas au redémarrage du service. Le débit réel n'a pas été mesuré : aucune suppression d'un plafond Nexus n'est garantie.
