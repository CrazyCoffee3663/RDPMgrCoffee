#!/usr/bin/env bash
# Планировщик coffsvr (Ubuntu, круглосуточно): новый upstream FreeRDP → кросс-сборка → релиз freerdp-<ver>.
# Скачивание: tarball+sha256 upstream с проверкой; загрузка: publish-freerdp.sh (gh, PAT contents:write).
# Кнопка «Обновить FreeRDP» в приложении подхватывает релиз сама.
#
# cron (crontab -e):
#   17 6 * * * cd $HOME/rdpmgrcoffee && git pull --ff-only && bash scripts/auto-freerdp.sh >> $HOME/freerdp-auto.log 2>&1
#
# При провале (патч не применился к новому upstream, ошибка сборки) релиз НЕ публикуется — смотреть лог.
set -euo pipefail
export PATH="$HOME/bin:$HOME/.local/bin:$PATH"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
REPO="${FREERDP_REPO:-CrazyCoffee3663/RDPMgrCoffee}"

UP="$(git ls-remote --tags https://github.com/FreeRDP/FreeRDP.git \
  | awk -F/ '/refs\/tags\/[0-9]+\.[0-9]+\.[0-9]+$/{print $3}' | sort -V | tail -1)"
[ -n "$UP" ] || { echo "не удалось получить теги upstream" >&2; exit 1; }
OURS="$(gh release list --repo "$REPO" --limit 200 --json tagName --jq '.[].tagName' \
  | sed -n 's/^freerdp-//p' | sort -V | tail -1)"
if [ "$UP" = "$OURS" ]; then
  echo "актуально: freerdp-$OURS"
  exit 0
fi
echo "новая версия upstream: $UP (у нас: ${OURS:-нет})"
bash "$HERE/scripts/build-freerdp-cross.sh" "$UP"
bash "$HERE/scripts/publish-freerdp.sh" "$UP"