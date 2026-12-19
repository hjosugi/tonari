# Only for tonari's compact audit fixtures. Session IDs are hexadecimal.
BEGIN { FS = "\"" }
{
    id = ev = ""
    for (i = 2; i < NF; i += 2) {
        if ($i == "session_id") id = $(i + 2)
        if ($i == "event") ev = $(i + 2)
    }
    if (id !~ /^[[:xdigit:]]+$/ || !ev) bad = 1
    if (ev == "connect" || ev == "disconnect" || ev ~ /^sleep_/)
        rec[id] = rec[id] "," ev
}
END {
    expected = ",connect,sleep_inhibited,sleep_released,disconnect"
    if (mode == "fail") expected = ",connect,sleep_inhibit_failed,disconnect"
    if (mode == "off") expected = ",connect,disconnect"
    for (id in rec) {
        if (rec[id] != expected) bad = 1
        else n++
    }
    if (bad || !n) exit 1
    print "sleep policy verified for", n, "sessions"
}
