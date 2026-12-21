set -e

if ! /usr/bin/nc -z 127.0.0.1 [SSHPORT] 2>/dev/null; then
    echo "Warning: no sshd detected on port [SSHPORT]. Pigeons won't be able to deliver connections."
    echo "  Enable Remote Login in System Settings to start sshd."
    echo ""
fi

PLIST_PATH="/Library/LaunchDaemons/computer.pigeons.daemon.plist"

cat > "$PLIST_PATH" <<'PLIST_EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>computer.pigeons.daemon</string>
    <key>ProgramArguments</key>
    <array>
        <string>[BINARYPATH]</string>
        <string>roost</string>
        <string>--ssh-port</string>
        <string>[SSHPORT]</string>[RELAYARGS]
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>EnvironmentVariables</key>
    <dict>
        <key>RUST_LOG</key>
        <string>info</string>
    </dict>
    <key>WorkingDirectory</key>
    <string>/var/root</string>
    <key>StandardOutPath</key>
    <string>/var/log/pigeons.log</string>
    <key>StandardErrorPath</key>
    <string>/var/log/pigeons.log</string>
</dict>
</plist>
PLIST_EOF

echo "starting pigeons..."
if launchctl list 2>/dev/null | grep -q computer.pigeons.daemon; then
    # Already running; bootout first so we can re-bootstrap with new config
    launchctl bootout system/computer.pigeons.daemon || true
    sleep 1
fi

launchctl bootstrap system "$PLIST_PATH"

echo "done"
