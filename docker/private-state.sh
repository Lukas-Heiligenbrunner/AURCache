#!/bin/sh
# Close the server's private state to other users before it starts.
#
# The images run aurcache-sandbox as root, so it parses PKGBUILDs as
# `aurcache-parse` and file permissions confine the parse on any kernel; it
# refuses to parse when one of these directories is open to other users.
# Setting the modes here, at every start, keeps that a property of the image
# rather than something each place that creates a file must remember, and
# fixes a volume a 0.5 image created on the first boot after the upgrade.
#
# Directory modes are enough: a 0700 directory shuts out other users whatever
# modes the files inside carry. The repository is not here: it is public over
# HTTP, and the nginx `repo` container reads it as another user.
#
# The paths follow the server's own defaults and environment overrides.
set -eu

for dir in \
    ./db \
    "${AURCACHE_CA_DIR:-./data/ca}" \
    "${AURCACHE_SSH_DIR:-./data/ssh}" \
    "${AURCACHE_BUILD_LOG_PATH:-./build_logs}" \
    "${AURCACHE_SOURCE_CACHE_PATH:-./source_cache}"; do
    mkdir -p "$dir"
    chmod 0700 "$dir"
done

# The hybrid image keeps its environment file in /etc/aurcache. In any image,
# a bind mount of a file under /etc/aurcache makes Docker create the directory
# with mode 755. Removing the "other" bits is enough for the parse, unless the
# directory belongs to the parse user or its group. A closed directory stays
# as it is, because it can be a read-only mount.
if [ -d /etc/aurcache ] && [ -n "$(find /etc/aurcache -maxdepth 0 -perm /o=rwx)" ]; then
    chmod o-rwx /etc/aurcache
fi
