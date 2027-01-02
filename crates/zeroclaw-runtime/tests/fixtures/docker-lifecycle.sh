#!/bin/sh
# Simulate a daemon resource independently of the CLI's lifetime. No Docker
# daemon, global environment changes, or executable rewrites are needed.
set -eu
state=${ZEROCLAW_DOCKER_TEST_STATE:?}

create_container() {
    # The test reads the name as soon as "created" exists. Publish it only
    # after both the name and the simulated container are ready.
    printf '%s' "$name" > "$state/created.tmp"
    /bin/mkdir "$state/$name"
    /bin/mv "$state/created.tmp" "$state/created"
}

if [ -f "$state/record-env" ]; then
    printf '%s\n%s\n%s\n' "${DOCKER_HOST-unset}" "${DOCKER_CONTEXT-unset}" \
        "${ZC_CLEANUP_DAEMON_ONLY-unset}" > "$state/$1-env"
fi

case "$1" in
    run)
        [ "$2" = "--name" ]
        name=$3
        printf '%s\n' "$$" > "$state/launcher-pid"
        if [ -f "$state/fail-launch" ]; then
            echo 'cannot start fixture container' >&2
            exit 125
        fi
        : > "$state/launcher-ready"
        while [ -f "$state/defer-create" ]; do /bin/sleep 0.02; done
        create_container
        if [ -f "$state/emit-before-cleanup" ]; then
            echo partial-output
            echo partial-diagnostic >&2
        fi
        if [ -f "$state/succeed-summary" ]; then
            /bin/rmdir "$state/$name"
            echo 'test result: ok. 4 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s'
            exit 0
        fi
        if [ -f "$state/succeed" ]; then
            /bin/rmdir "$state/$name"
            echo completed
            echo notice >&2
            exit 0
        fi
        while [ -d "$state/$name" ]; do /bin/sleep 0.02; done
        exit 137
        ;;
    rm)
        [ "$2" = "--force" ]
        [ "$3" = "--" ]
        name=$4
        printf '%s' "$name" > "$state/cleanup-target"
        if [ -f "$state/unknown-cleanup" ]; then exit 0; fi
        if [ -f "$state/malformed-cleanup" ]; then echo unexpected-resource; exit 0; fi
        if [ -f "$state/fail-cleanup" ]; then
            echo 'daemon unavailable' >&2
            exit 1
        fi
        while [ -f "$state/hang-cleanup" ]; do /bin/sleep 0.02; done
        if [ -f "$state/created" ] && [ -d "$state/$name" ]; then
            /bin/rmdir "$state/$name"
            echo "$name"
            exit 0
        fi
        if [ -f "$state/create-after-miss" ]; then
            # This response observed absence, but creation and launcher exit
            # happen before the caller receives it. That absence is stale.
            /bin/rm "$state/create-after-miss"
            create_container
            read -r launcher < "$state/launcher-pid"
            /bin/kill -KILL "$launcher"
            /bin/sleep 0.05
        fi
        if [ -f "$state/silent-absence" ]; then exit 0; fi
        echo "Error response from daemon: No such container: $name" >&2
        if [ -f "$state/successful-absence" ]; then exit 0; fi
        exit 1
        ;;
    *) exit 2 ;;
esac
