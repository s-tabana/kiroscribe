#!/usr/bin/env bash
set -eu

limit=${APT_ATTEMPT_TIMEOUT:-5m}
for attempt in 1 2 3; do
  # timeout の信号が apt-get と dpkg に届くようにします。
  # Dpkg::Use-Pty=0 を指定すると、apt-get は dpkg を同じプロセスグループで実行します。
  sudo timeout --verbose --kill-after=10s "$limit" bash -ec '
    if (( $1 > 1 )); then
      # 展開の途中で中断すると依存関係が不足するため、install -f で補います。
      dpkg --configure -a ||
        apt-get -o Dpkg::Use-Pty=0 install -f -y --no-install-recommends
    fi
    shift
    apt-get update
    if [[ $1 == --webdriver ]]; then
      shift
      apt-get -o Dpkg::Use-Pty=0 install -y --no-install-recommends "$@"
      apt-get -o Dpkg::Use-Pty=0 install -y --no-install-recommends webkitgtk-webdriver ||
        apt-get -o Dpkg::Use-Pty=0 install -y --no-install-recommends webkit2gtk-driver
    else
      apt-get -o Dpkg::Use-Pty=0 install -y --no-install-recommends "$@"
    fi
  ' bash "$attempt" "$@" && exit 0
  result=$?
  # timeout は通常の時間切れで 124、強制終了で 137 を返します。
  if (( result != 124 && result != 137 )); then
    exit "$result"
  fi
  echo "パッケージの導入が制限時間（$limit）を超えました（$attempt/3 回）。対象: $*" >&2
done
exit "$result"
