# Передача задачи: довести кросс-сборку FreeRDP на coffsvr до рабочего автообновления

Исполнитель: локальная модель с доступом к coffsvr (Ubuntu, пользователь `crcoff`, машина круглосуточная).
Задача рутинная (отладка bash/cmake), архитектуру приложения НЕ менять.

## 1. Цель и критерии приёмки

Автоматизация: раз в сутки coffsvr проверяет upstream FreeRDP, при новой версии кросс-собирает
облегчённый Windows-бандл (mingw-w64) и публикует релиз `freerdp-<ver>` в
`CrazyCoffee3663/RDPMgrCoffee`. Кнопка «Обновить FreeRDP» в приложении подхватывает релиз сама.

Done when:
1. `bash scripts/build-freerdp-cross.sh 3.33.1` на coffsvr завершается успешно и
   `du -sh src-tauri/resources/freerdp` показывает ~5–10 МБ.
2. В бандле есть: `wfreerdp.exe`, `version.txt` (=3.33.1), DLL зависимостей
   (zlib, cjson, uriparser, openssl crypto/ssl), runtime mingw (`libwinpthread-1.dll`,
   `libgcc_s_seh-1.dll`, `libstdc++-6.dll`), `ossl-modules/legacy.dll` (провайдер MD4 для NTLM).
   FFmpeg-зависимостей быть НЕ должно.
3. `bash scripts/auto-freerdp.sh` отрабатывает цикл detect→build→publish без ошибок
   (при равных версиях — «актуально», exit 0; публикацию существующего 3.33.1 не форсировать, см. §6).
4. cron настроен по `scripts/coffsvr-setup.md` §5, лог пишется в `~/freerdp-auto.log`.
5. Все правки скриптов закоммичены и запушены в github main (см. §7), Windows-путь
   (`build-freerdp.sh` + `publish-freerdp.sh` из MSYS2) остаётся рабочим.

## 2. Контекст и файлы

- Репозиторий на coffsvr: `~/rdpmgrcoffee` (клон github main). WORK по умолчанию:
  `~/rdpmgrcoffee/../freerdp-build` = `~/freerdp-build`.
- `scripts/build-freerdp-cross.sh` — кросс-сборка (отлаживаемый файл).
- `scripts/build-freerdp.sh` — ЭТАЛОН состава бандла и cmake-флагов (Windows/MSYS2 UCRT64).
  Кросс-скрипт обязан давать тот же состав: обход зависимостей objdump'ом, только нужные DLL,
  `ossl-modules/legacy.dll`, `version.txt`, плоский архив.
- `scripts/auto-freerdp.sh` — оркестратор для cron (detect через `git ls-remote --tags`,
  сравнение с `gh release list`, затем build+publish).
- `scripts/publish-freerdp.sh` — публикация (zip на Linux, 7z на Windows; gh release create/upload).
- `scripts/coffsvr-setup.md` — установка пакетов, gh+PAT, cron.
- `scripts/freerdp-patches/*.patch` — обязательные патчи; если патч не применился к новому
  upstream — скрипт обязан падать ДО публикации (так и задумано).

Пакеты на coffsvr уже стоят: mingw-w64, cmake (3.28), ninja-build, patch, curl, zip, perl, make,
pkg-config, git. Кросс-компилятор: `x86_64-w64-mingw32-gcc`. Зависимости кросс-собираются в
`$WORK/cross-prefix` и кешируются маркерами `.zlib-done`, `.openssl-done`, `.cjson-done`,
`.uriparser-done` (openssl 3.5.4, zlib 1.3.1, cjson 1.7.18, uriparser 0.9.8).

## 3. Текущее состояние и симптомы (факты, не гипотезы)

Запуск 1: зависимости собрались (маркеры созданы), FreeRDP cmake упал:
`Could NOT find OpenSSL ... (missing: OPENSSL_CRYPTO_LIBRARY OPENSSL_INCLUDE_DIR)` при
`-DOPENSSL_ROOT_DIR=$PREFIX`. ZLIB при этом найден (`cross-prefix/lib/libzlib.dll.a`).

Запуск 2 (после фикса явных кеш-переменных): скрипт молча exit 1 — `ls|head` при
`set -euo pipefail` и несуществующем глобе. Исправлено на nullglob-массивы.

Запуск 3 (текущий, `bash -x`): все четыре маркера существуют, блоки зависимостей пропускаются,
но `cross-prefix/lib` НЕ содержит ни `libcrypto*.dll.a`, ни `libcrypto*.lib` (то же для libssl) →
скрипт падает с «openssl не найден ... сборка зависимости не удалась».
Вывод: блок openssl в запуске 1 формально прошёл (`Configure && make && make install_sw && touch`),
но импортные библиотеки shared не появились там, где ожидаются. Что именно установилось — неизвестно.

## 4. Диагностика (сначала факты, потом правки)

```bash
cd ~/rdpmgrcoffee
ls -la ../freerdp-build/cross-prefix/lib ../freerdp-build/cross-prefix/bin
find ../freerdp-build/cross-prefix -iname '*crypto*' -o -iname '*ssl*' | head -30
ls ../freerdp-build/cross-prefix/lib/ossl-modules 2>/dev/null
ls ../freerdp-build/src
# что реально собрал openssl:
grep -E 'target|shared|no-shared' ../freerdp-build/src/openssl-3.5.4/configdata.pm | head -20
```

Проверить ВСЕ четыре зависимости по файлам, а не по маркерам (zlib подтверждён; cjson/uriparser —
нет: `find cross-prefix -iname '*cjson*' -o -iname '*uriparser*'`).

Типовые причины, которые нужно исключить/подтвердить:
- openssl собрался статическим (`libcrypto.a`/`libssl.a` без shared) — тогда `shared` не применился
  или install_sw положил только статику; для бандла нужны DLL+импортные библиотеки;
- другая раскладка установки (`lib64`, иные имена импортных библиотек);
- `make install_sw` отработал частично, но маркер всё равно создан (цепочка `&&` это исключает —
  проверить, не создавался ли маркер иначе).

## 5. Починка

1. Удалить stale-маркер `$WORK/cross-prefix/.openssl-done` (и при необходимости каталог
   `src/openssl-3.5.4`), чтобы блок пересобрался; либо выполнить шаги openssl вручную с логом:
   ```bash
   cd ~/freerdp-build/src/openssl-3.5.4
   ./Configure mingw64 --cross-compile-prefix=x86_64-w64-mingw32- \
     --prefix="$HOME/freerdp-build/cross-prefix" --openssldir="$HOME/freerdp-build/cross-prefix/ssl" shared
   make -j"$(nproc)"
   make install_sw
   ```
   После установки ОБЯЗАТЕЛЬНО проверить наличие DLL (`bin/libcrypto-3-x64.dll` или фактическое имя)
   и импортной библиотеки в `lib/`; если имена отличаются от `libcrypto*.dll.a` — расширить globs
   в `build-freerdp-cross.sh` под реальные имена (массивы nullglob, НЕ `ls|head`).
2. Аналогично проверить/починить cjson и uriparser, если их файлов нет (маркеры удалить).
3. В скрипте уже заданы явные `-DOPENSSL_INCLUDE_DIR/-DOPENSSL_CRYPTO_LIBRARY/-DOPENSSL_SSL_LIBRARY`
   и `-DcJSON_DIR/-Duriparser_DIR` — сохранить; они обходят капризы FindOpenSSL/config-mode в
   кросс-окружении (CMAKE_FIND_ROOT_PATH_MODE ONLY).
4. Ловушки bash, которые уже наступали и которых избегать: `set -euo pipefail` + команда с
   ненулевым кодом в конце итерации/пайплайна = тихий exit. Использовать `if`, nullglob-массивы,
   `|| true` только там, где ошибка допустима.
5. Повторять `bash scripts/build-freerdp-cross.sh 3.33.1` до успеха; при новых ошибках cmake/build —
   чинить по выводу (кросс-специфика FreeRDP: winpr, Media Foundation headers есть в mingw-w64).
   Кеш cmake в `$WORK/build-3.33.1` обновляется переданными `-D`; при странных кеш-эффектах
   удалить каталог build.

## 6. Проверка бандла и публикация (осторожно)

- Состав и размер — по §1.2; сравнить с Windows-бандлом (эталон ~8 МБ).
- Релиз `freerdp-3.33.1` УЖЕ существует (Windows-сборка). НЕ перезаписывать его кросс-бандлом
  без проверки на Windows-машине: `publish-freerdp.sh` при существующем релизе делает upload
  --clobber. Для теста достаточно сборки; публикацию 3.33.1 пропустить.
- Полный цикл `auto-freerdp.sh` при равных версиях должен сказать «актуально» и exit 0.
- Публикация новой версии возможна только когда upstream новее нашего релиза И бандл проверен
  (распаковать поверх `resources/freerdp` установленной программы на Windows, запустить сеанс,
  включая NTLM-подключение — legacy.dll обязателен).
- gh на coffsvr: проверить `gh auth status`; если нет — настроить по `coffsvr-setup.md` §2
  (fine-grained PAT, Contents: Read and write, только наш репозиторий).

## 7. Оформление результата

- Правки только в `scripts/*` (при необходимости `coffsvr-setup.md`); код приложения не трогать.
- Коммит и push в github main (`git push origin main` на coffsvr; PAT это позволяет).
  Внутренний remote Forgejo (origin в Windows-клоне) синхронизирует мейнтейнер отдельно —
  с coffsvr pushing в Forgejo не требуется.
- Версию приложения НЕ повышать (это не обновление приложения).
- Отчёт: что найдено (факты ls/configdata), что исправлено, вывод успешной сборки и du,
  статус cron, хеш коммита.

## 8. Быстрые команды

```bash
cd ~/rdpmgrcoffee && git pull --ff-only
bash scripts/build-freerdp-cross.sh 3.33.1          # отладка
bash -x scripts/build-freerdp-cross.sh 3.33.1 2>&1 | tail -40   # если тихо падает
du -sh src-tauri/resources/freerdp
bash scripts/auto-freerdp.sh                        # полный цикл
crontab -l                                          # проверка cron
```