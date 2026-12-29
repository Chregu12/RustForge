set -eu
umask 077
if [ -s /ca/ca.pem ] && [ -s /private/server.crt ] && [ -s /private/server.key ] && [ -s /private/pg_hba.conf ]; then
    openssl verify -CAfile /ca/ca.pem -verify_hostname postgres /private/server.crt
    exit
fi
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
openssl req -x509 -newkey ML-DSA-65 -noenc -days 3650 \
    -subj '/CN=Forge Compose PostgreSQL CA' -addext basicConstraints=critical,CA:TRUE \
    -keyout "$scratch/ca.key" -out "$scratch/ca.pem"
printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'keyUsage=critical,digitalSignature' \
    'extendedKeyUsage=serverAuth' 'subjectAltName=DNS:postgres' >"$scratch/server.ext"
openssl req -newkey ML-DSA-65 -noenc -subj '/CN=postgres' \
    -keyout "$scratch/server.key" -out "$scratch/server.csr"
openssl x509 -req -days 365 -in "$scratch/server.csr" -CA "$scratch/ca.pem" \
    -CAkey "$scratch/ca.key" -CAcreateserial -extfile "$scratch/server.ext" \
    -out "$scratch/server.crt"
printf '%s\n' 'local all all scram-sha-256' 'hostssl all all all scram-sha-256' >"$scratch/pg_hba.conf"
install -d -m 700 -o postgres -g postgres /private
install -m 600 -o postgres -g postgres "$scratch/server.key" /private/server.key
install -m 644 -o postgres -g postgres "$scratch/server.crt" /private/server.crt
install -m 644 -o postgres -g postgres "$scratch/pg_hba.conf" /private/pg_hba.conf
install -m 644 "$scratch/ca.pem" /ca/ca.pem
