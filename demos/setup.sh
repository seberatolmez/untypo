# Sourced by the tapes: a clean home directory that looks like a small server.
export HOME=/home/ops HISTFILE=/dev/null TERM=xterm-256color
mkdir -p "$HOME/srv/payments/configs" "$HOME/srv/logs"
cat > "$HOME/.bashrc" <<'RC'
PS1='\[\e[1;32m\]ops@prod\[\e[0m\]:\[\e[1;34m\]\w\[\e[0m\]$ '
bind 'set bell-style none'
RC
cd "$HOME" || exit 1
touch srv/payments/configs/app.yml srv/payments/configs/database.yml srv/logs/app.log
git init -q -b main
git add .
git -c user.name=ops -c user.email=ops@example.com commit -q -m "Initial config"
echo "port: 8080" > srv/payments/configs/app.yml
clear
exec untypo
