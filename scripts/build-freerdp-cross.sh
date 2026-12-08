#!/usr/bin/env bash
# Кросс-сборка FreeRDP для Windows на Linux (Ubuntu, mingw-w64) — облегчённый бандл без FFmpeg.
# Для планировщика coffsvr (scripts/auto-freerdp.sh). На Windows — build-freerdp.sh (MSYS2 UCRT64).
# Пакеты: mingw-w64 cmake ninja-build patch curl zip perl make pkg-config
#
# Запуск: scripts/build-freerdp-cross.sh 3.33.1
# Результат: src-tauri/resources/freerdp (wfreerdp.exe и только нужные DLL), как у Windows-скрипта.
# Исходники FreeRDP проверяются по SHA-256 из выпуска upstream; зависимости пиннятся версиями.
set -euo pipefail

VER="${1:-3.33.1}"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
WORK="${WORK:-$HERE/../freerdp-build}"
OUT="$HERE/src-tauri/resources/freerdp"
SRC="$WORK/src/freerdp-$VER"
BUILD="$WORK/build-$VER"
PREFIX="$WORK/cross-prefix"
INSTALL="$WORK/install-$VER"
CROSS=x86_64-w64-mingw32-
URL="https://github.com/FreeRDP/FreeRDP/releases/download/$VER/freerdp-$VER.tar.gz"

mkdir -p "$WORK/src" "$PREFIX"
cd "$WORK/src"
if [ ! -d "$SRC" ]; then
  curl -sSLf -o "freerdp-$VER.tar.gz" "$URL"
  curl -sSLf -o "freerdp-$VER.tar.gz.sha256" "$URL.sha256"
  sha256sum -c "freerdp-$VER.tar.gz.sha256"
  tar xzf "freerdp-$VER.tar.gz"
fi
# Исправления из рецепта MSYS2 (scripts/freerdp-patches), один раз — логика как в build-freerdp.sh
if [ ! -f "$SRC/.rdpmgr-patched" ]; then
  for p in "$HERE"/scripts/freerdp-patches/*.patch; do
    [ -f "$p" ] || continue
    if patch -d "$SRC" -p1 --forward --dry-run < "$p" >/dev/null 2>&1; then
      patch -d "$SRC" -p1 --forward < "$p"
    elif ! patch -d "$SRC" -p1 -R --dry-run < "$p" >/dev/null 2>&1; then
      echo "Патч не применился к $VER: $p" >&2
      exit 1
    fi
  done
  touch "$SRC/.rdpmgr-patched"
fi

TC="$WORK/toolchain-mingw.cmake"
cat > "$TC" <<EOF
set(CMAKE_SYSTEM_NAME Windows)
# без явного процессора при кросс-сборке SIMD-макрос FreeRDP не даёт -mssse3/-mavx2 источникам
set(CMAKE_SYSTEM_PROCESSOR x86_64)
set(CMAKE_C_COMPILER ${CROSS}gcc)
set(CMAKE_CXX_COMPILER ${CROSS}g++)
set(CMAKE_RC_COMPILER ${CROSS}windres)
set(CMAKE_FIND_ROOT_PATH "$PREFIX")
set(CMAKE_PREFIX_PATH "$PREFIX")
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
EOF
export PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig"

# Зависимости кросс-сборкой, кешируются в cross-prefix (маркеры .done)
if [ ! -f "$PREFIX/.zlib-done" ]; then
  curl -sSLf -o zlib-1.3.1.tar.gz https://github.com/madler/zlib/releases/download/v1.3.1/zlib-1.3.1.tar.gz
  tar xzf zlib-1.3.1.tar.gz
  cmake -S zlib-1.3.1 -B zlib-build -G Ninja -DCMAKE_TOOLCHAIN_FILE="$TC" \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$PREFIX" -DBUILD_SHARED_LIBS=ON
  cmake --build zlib-build -j "$(nproc)" && cmake --install zlib-build
  touch "$PREFIX/.zlib-done"
fi
if [ ! -f "$PREFIX/.openssl-done" ]; then
  curl -sSLf -o openssl-3.5.4.tar.gz https://github.com/openssl/openssl/releases/download/openssl-3.5.4/openssl-3.5.4.tar.gz
  curl -sSLf -o openssl-3.5.4.tar.gz.sha256 https://github.com/openssl/openssl/releases/download/openssl-3.5.4/openssl-3.5.4.tar.gz.sha256
  sha256sum -c openssl-3.5.4.tar.gz.sha256
  tar xzf openssl-3.5.4.tar.gz
  # mingw64 по умолчанию ставит библиотеки в lib64 — фиксируем lib, как ожидает остальной скрипт
  (cd openssl-3.5.4 && ./Configure mingw64 --cross-compile-prefix="$CROSS" \
    --prefix="$PREFIX" --openssldir="$PREFIX/ssl" --libdir=lib shared \
    && make -j "$(nproc)" && make install_sw)
  [ -f "$PREFIX/lib/libcrypto.dll.a" ] && [ -f "$PREFIX/lib/libssl.dll.a" ] \
    || { echo "openssl install_sw не положил импортные библиотеки в $PREFIX/lib" >&2; exit 1; }
  touch "$PREFIX/.openssl-done"
fi
if [ ! -f "$PREFIX/.cjson-done" ]; then
  curl -sSLf -o cjson-1.7.18.tar.gz https://github.com/DaveGamble/cJSON/archive/refs/tags/v1.7.18.tar.gz
  tar xzf cjson-1.7.18.tar.gz
  cmake -S cJSON-1.7.18 -B cjson-build -G Ninja -DCMAKE_TOOLCHAIN_FILE="$TC" \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$PREFIX" \
    -DBUILD_SHARED_LIBS=ON -DENABLE_CJSON_TEST=OFF
  cmake --build cjson-build -j "$(nproc)" && cmake --install cjson-build
  touch "$PREFIX/.cjson-done"
fi
if [ ! -f "$PREFIX/.uriparser-done" ]; then
  curl -sSLf -o uriparser-0.9.8.tar.gz https://github.com/uriparser/uriparser/releases/download/uriparser-0.9.8/uriparser-0.9.8.tar.gz
  tar xzf uriparser-0.9.8.tar.gz
  cmake -S uriparser-0.9.8 -B uriparser-build -G Ninja -DCMAKE_TOOLCHAIN_FILE="$TC" \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$PREFIX" \
    -DBUILD_SHARED_LIBS=ON -DURIPARSER_BUILD_DOCS=OFF -DURIPARSER_BUILD_TESTS=OFF
  cmake --build uriparser-build -j "$(nproc)" && cmake --install uriparser-build
  touch "$PREFIX/.uriparser-done"
fi

# FindOpenSSL в кросс-окружении не находит mingw-импортные библиотеки и заголовки
# (ошибка OPENSSL_CRYPTO_LIBRARY/OPENSSL_INCLUDE_DIR при пустом поиске) — задаём кеш-переменные явно
# nullglob-массивы вместо ls|head: при pipefail несуществующий глоб ронял скрипт молча
shopt -s nullglob
libs=("$PREFIX"/lib/libcrypto*.dll.a "$PREFIX"/lib/libcrypto*.lib)
CRYPTO_LIB="${libs[0]:-}"
libs=("$PREFIX"/lib/libssl*.dll.a "$PREFIX"/lib/libssl*.lib)
SSL_LIB="${libs[0]:-}"
shopt -u nullglob
[ -n "$CRYPTO_LIB" ] && [ -n "$SSL_LIB" ] || { echo "openssl не найден в $PREFIX/lib — сборка зависимости не удалась" >&2; exit 1; }
EXTRA=""
[ -d "$PREFIX/lib/cmake/cJSON" ] && EXTRA="$EXTRA -DcJSON_DIR=$PREFIX/lib/cmake/cJSON"
[ -d "$PREFIX/lib/cmake/uriparser" ] && EXTRA="$EXTRA -Duriparser_DIR=$PREFIX/lib/cmake/uriparser"

# FreeRDP: те же облегчённые флаги, что в build-freerdp.sh
# MINGW-ветка FindOpenSSL перезаписывает OPENSSL_CRYPTO/SSL_LIBRARY результатами
# find_library(LIB_EAY/SSL_EAY) — задаём и их, иначе наши -DOPENSSL_* игнорируются
cmake -S "$SRC" -B "$BUILD" -G Ninja \
  -DCMAKE_TOOLCHAIN_FILE="$TC" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="$INSTALL" \
  -DBUILD_TESTING=OFF \
  -DCMAKE_C_FLAGS="-D__STDC_NO_THREADS__=1 -Wno-incompatible-pointer-types" \
  -DUSE_UNWIND=OFF -DWITH_WIN_CONSOLE=ON \
  -DWITH_CLIENT_WINDOWS=ON -DWITH_CLIENT_SDL=OFF -DWITH_CLIENT_SDL3=OFF \
  -DWITH_SERVER=OFF -DWITH_SHADOW=OFF -DWITH_PROXY=OFF -DWITH_SAMPLE=OFF \
  -DWITH_WINPR_TOOLS=ON -DWITH_WINPR_TOOLS_CLI=OFF -DWITH_MANPAGES=OFF -DWITH_DOCUMENTATION=OFF \
  -DWITH_FFMPEG=OFF -DWITH_DSP_FFMPEG=OFF -DWITH_VIDEO_FFMPEG=OFF -DWITH_SWSCALE=OFF \
  -DWITH_MEDIA_FOUNDATION=ON -DWITH_OPENH264=OFF -DWITH_GFX_AV1=OFF \
  -DWITH_CAIRO=OFF -DWITH_JPEG=OFF -DWITH_WEBP=OFF -DWITH_OPUS=OFF -DWITH_FDK_AAC=OFF \
  -DWITH_KRB5=OFF -DWITH_FUSE=OFF -DWITH_AAD=OFF -DWITH_WEBVIEW_AAD_AUTH_HELPER=OFF \
  -DCHANNEL_URBDRC=OFF \
  -DWITH_INTERNAL_MD4=ON -DWITH_INTERNAL_RC4=ON -DWITH_INTERNAL_MD5=ON \
  -DWITH_WINDOWS_CERT_STORE=ON \
  -DWITH_URIPARSER=ON -DWITH_CJSON=ON \
  -DWITH_SIMD=ON \
  -DOPENSSL_ROOT_DIR="$PREFIX" \
  -DOPENSSL_INCLUDE_DIR="$PREFIX/include" \
  -DOPENSSL_CRYPTO_LIBRARY="$CRYPTO_LIB" \
  -DOPENSSL_SSL_LIBRARY="$SSL_LIB" \
  -DLIB_EAY="$CRYPTO_LIB" \
  -DSSL_EAY="$SSL_LIB" \
  $EXTRA
cmake --build "$BUILD" -j "$(nproc)"
cmake --install "$BUILD"

# Собрать wfreerdp.exe и его зависимости: DLL из установки, cross-prefix и runtime mingw-w64
rm -rf "$OUT.new" && mkdir -p "$OUT.new"
cp "$INSTALL/bin/wfreerdp.exe" "$OUT.new/"
declare -A BUILT
while IFS= read -r p; do BUILT["${p##*/}"]="$p"; done < <(find "$BUILD" -type f -name '*.dll')
RUNTIME_DIRS=""
for d in libwinpthread-1.dll libgcc_s_seh-1.dll libstdc++-6.dll; do
  p="$(${CROSS}gcc -print-file-name="$d")"
  if [ -f "$p" ]; then RUNTIME_DIRS="$RUNTIME_DIRS $(dirname "$p")"; fi
done
seen=""
queue="$OUT.new/wfreerdp.exe"
while [ -n "$queue" ]; do
  f="${queue%%$'\n'*}"; [ "$queue" = "$f" ] && queue="" || queue="${queue#*$'\n'}"
  for dll in $("${CROSS}objdump" -p "$f" | awk '/DLL Name:/ {print $3}'); do
    case " $seen " in *" ${dll,,} "*) continue ;; esac
    seen="$seen ${dll,,}"
    for dir in "$INSTALL/bin" "$PREFIX/bin" $RUNTIME_DIRS; do
      if [ -f "$dir/$dll" ]; then
        cp "$dir/$dll" "$OUT.new/"
        queue="$queue"$'\n'"$OUT.new/$dll"
        break
      fi
    done
    if [ ! -f "$OUT.new/$dll" ] && [ -n "${BUILT[$dll]:-}" ]; then
      cp "${BUILT[$dll]}" "$OUT.new/"
      queue="$queue"$'\n'"$OUT.new/$dll"
    fi
  done
  queue="${queue#$'\n'}"
done
if [ -d "$INSTALL/lib/freerdp3" ]; then cp -r "$INSTALL/lib/freerdp3" "$OUT.new/"; fi
# Провайдер OpenSSL legacy (MD4) для NTLM; грузится через OPENSSL_MODULES
mkdir -p "$OUT.new/ossl-modules"
cp "$PREFIX/lib/ossl-modules/legacy.dll" "$OUT.new/ossl-modules/"
# strip: DLL из ubuntu-сборок несут символы (~18M); MSYS2-пакеты эталона уже stripped
"${CROSS}strip" "$OUT.new/wfreerdp.exe" "$OUT.new"/*.dll "$OUT.new/ossl-modules/legacy.dll"
echo "$VER" > "$OUT.new/version.txt"
rm -rf "$OUT.old"; [ -d "$OUT" ] && mv "$OUT" "$OUT.old"
mv "$OUT.new" "$OUT"
echo "Готово: $OUT ($(du -sh "$OUT" | cut -f1)), прежняя версия — $OUT.old"