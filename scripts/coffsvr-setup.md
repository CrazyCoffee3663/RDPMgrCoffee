# Автообновление FreeRDP-бандла на coffsvr (Ubuntu)

Планировщик раз в сутки: новый upstream FreeRDP → скачивание tarball+sha256 (с проверкой) →
кросс-сборка mingw-w64 (`build-freerdp-cross.sh`, те же облегчённые флаги и патчи, что у
Windows-скрипта) → публикация релиза `freerdp-<ver>` (`publish-freerdp.sh`, zip+sha256).
Кнопка «Обновить FreeRDP» в приложении подхватывает релиз сама — приложение менять не нужно.
При провале сборки/патчей релиз НЕ публикуется (смотреть лог). Ручные скрипты остаются запасным путём.

## 1. Пакеты

```bash
sudo apt update
sudo apt install -y mingw-w64 cmake ninja-build patch curl zip perl make pkg-config git
```

## 2. gh и токен

gh — бинарником в `~/bin` (apt-репозиторий GitHub тоже подойдёт):

```bash
mkdir -p ~/bin
curl -sSLf https://github.com/cli/cli/releases/download/v2.63.2/gh_2.63.2_linux_amd64.tar.gz | tar xz -C /tmp
cp /tmp/gh_2.63.2_linux_amd64/bin/gh ~/bin/
```

(версию gh можно взять свежую со страницы releases cli/cli)

Токен: GitHub → Settings → Developer settings → **Fine-grained personal access tokens** →
Repository access: только `CrazyCoffee3663/RDPMgrCoffee` → Permissions: **Contents: Read and write**.

```bash
~/bin/gh auth login   # вставить токен; либо export GH_TOKEN=<токен> в окружении cron
```

## 3. Репозиторий

```bash
git clone https://github.com/CrazyCoffee3663/RDPMgrCoffee.git ~/rdpmgrcoffee
```

## 4. Пробный запуск (вручную, до cron)

```bash
cd ~/rdpmgrcoffee
bash scripts/build-freerdp-cross.sh 3.33.1   # версия, что уже опубликована — соберётся и сравнится
du -sh src-tauri/resources/freerdp           # ожидается ~8 МБ, как у Windows-бандла
```

Первая сборка зависимостей (openssl и пр.) занимает несколько минут; дальше кешируется в
`../freerdp-build/cross-prefix`. Полученный бандл можно проверить на Windows-машине: распаковать
поверх `resources/freerdp` установленной программы и запустить сеанс (в т.ч. NTLM-подключение).

Полный цикл вручную: `bash scripts/auto-freerdp.sh` (если upstream новее нашего релиза — соберёт и опубликует).

## 5. cron

```bash
crontab -e
```

```
17 6 * * * cd $HOME/rdpmgrcoffee && git pull --ff-only && bash scripts/auto-freerdp.sh >> $HOME/freerdp-auto.log 2>&1
```

`auto-freerdp.sh` сам добавляет `~/bin` в PATH. Лог: `~/freerdp-auto.log`.

## 6. Если сборка упала

- «Патч не применился к <ver>» — upstream изменил код; поправить `scripts/freerdp-patches/*.patch`
  (или удалить ставший ненужным патч), запушить — cron подхватит на следующем запуске.
- Иные ошибки — смотреть лог; зависимости пиннены версиями (openssl 3.5.4, zlib 1.3.1,
  cjson 1.7.18, uriparser 0.9.8), при необходимости обновить пины в `build-freerdp-cross.sh`.
- Windows-сборка `build-freerdp.sh` + `publish-freerdp.sh` остаётся полностью рабочей альтернативой.

## Отличие Linux-бандла от Windows-бандла

mingw-w64 Ubuntu линкует с msvcrt (а не UCRT, как MSYS2 ucrt64) — на Windows 10/11 msvcrt
присутствует в системе; runtime-DLL (libwinpthread/libgcc/libstdc++) кладутся в бандл обходом
зависимостей, как и в Windows-скрипте. Состав бандла (wfreerdp.exe + DLL + ossl-modules/legacy.dll)
и формат архива идентичны, поэтому приложение принимает его без изменений.