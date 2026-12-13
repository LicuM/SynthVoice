#!/bin/sh
# certbot DEPLOY hook — publish the cert to the voice service.
#
# The service runs as the unprivileged `synthvoice` user and therefore cannot read
# /etc/letsencrypt/{live,archive} (root-only, 0700). Rather than loosen those, copy
# the two files it needs into /etc/synthvoice/tls/ owned by synthvoice:synthvoice, key
# mode 0640. Written to a temp name and moved into place so the service never sees
# a half-written key.
#
# RENEWED_LINEAGE is set by certbot to /etc/letsencrypt/live/<name>.
set -eu

: "${RENEWED_LINEAGE:?deploy hook invoked without RENEWED_LINEAGE}"

DEST=/etc/synthvoice/tls
install -d -o root -g synthvoice -m 0750 "$DEST"

# ROOT owns these; the service only reads them. That matters here because LXC's
# container-wide systemd drop-in clears ReadOnlyPaths=, so a compromised service
# would otherwise be able to rewrite its own TLS material.
install -o root -g synthvoice -m 0644 "$RENEWED_LINEAGE/fullchain.pem" "$DEST/.fullchain.pem.new"
install -o root -g synthvoice -m 0640 "$RENEWED_LINEAGE/privkey.pem"   "$DEST/.privkey.pem.new"
mv -f "$DEST/.fullchain.pem.new" "$DEST/fullchain.pem"
mv -f "$DEST/.privkey.pem.new"   "$DEST/privkey.pem"

# Harmless until the unit exists; picks up the new cert once it does.
systemctl reload-or-restart synthvoice.service 2>/dev/null || true
exit 0
