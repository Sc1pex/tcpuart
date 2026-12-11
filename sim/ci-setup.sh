#!/usr/bin/env bash
# Builds the firmware for QEMU in server/build-qemu and installs QEMU in
# $IDF_TOOLS_PATH, using a minimal ESP-IDF instead of the full 4.7 GB image.
#
# Needs git, python3 (with venv), cmake and ninja.
# Usage: IDF_PATH=<new dir> IDF_TOOLS_PATH=<new dir> sim/ci-setup.sh
set -euo pipefail

IDF_VERSION=v5.5.4
# A missing submodule makes the build fail with a missing file
SUBMODULES=(
    components/bootloader/subproject/components/micro-ecc/micro-ecc
    components/cmock/CMock
    components/esp_coex/lib
    components/esp_phy/lib
    components/esp_wifi/lib
    components/heap/tlsf
    components/json/cJSON
    components/lwip/lwip
    components/mbedtls/mbedtls
    components/mqtt/esp-mqtt
    components/protobuf-c/protobuf-c
    components/spiffs/spiffs
    components/unity/unity
)

: "${IDF_PATH:?}" "${IDF_TOOLS_PATH:?}"
export IDF_PATH IDF_TOOLS_PATH

git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$IDF_VERSION" \
    https://github.com/espressif/esp-idf.git "$IDF_PATH"
git -C "$IDF_PATH" submodule --quiet update --init --depth 1 "${SUBMODULES[@]}"

idf_tools() {
    python3 "$IDF_PATH/tools/idf_tools.py" --non-interactive "$@"
}
idf_tools install xtensa-esp-elf esp-rom-elfs qemu-xtensa
idf_tools install-python-env

# export.sh fails if any of the tools that are not needed are missing
export ESP_IDF_VERSION=5.5
export IDF_SKIP_CHECK_SUBMODULES=1
IDF_PYTHON_ENV_PATH=$(echo "$IDF_TOOLS_PATH"/python_env/*)
ESP_ROM_ELF_DIR=$(echo "$IDF_TOOLS_PATH"/tools/esp-rom-elfs/*)/
export IDF_PYTHON_ENV_PATH ESP_ROM_ELF_DIR
PATH=$IDF_PYTHON_ENV_PATH/bin:$(echo "$IDF_TOOLS_PATH"/tools/xtensa-esp-elf/*/xtensa-esp-elf/bin):$PATH

cd "$(dirname "$0")/../server"
python "$IDF_PATH/tools/idf.py" -B build-qemu -D SDKCONFIG=build-qemu/sdkconfig \
    -D SDKCONFIG_DEFAULTS=sdkconfig.defaults.qemu -D IDF_TARGET=esp32s3 build
