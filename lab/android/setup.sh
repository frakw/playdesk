#!/bin/sh
# playdesk lab: Android emulator in ~/android (no system changes)
set -e
mkdir -p ~/android/dl
cd ~/android
if [ ! -x jdk/bin/java ]; then
  curl -sSL -o dl/jdk.tgz "https://api.adoptium.net/v3/binary/latest/21/ga/linux/x64/jdk/hotspot/normal/eclipse"
  mkdir -p jdk && tar -xzf dl/jdk.tgz -C jdk --strip-components=1
fi
export JAVA_HOME=$HOME/android/jdk
if [ ! -x sdk/cmdline-tools/latest/bin/sdkmanager ]; then
  zip=$(curl -sS https://dl.google.com/android/repository/repository2-3.xml | grep -o "commandlinetools-linux-[0-9]*_latest.zip" | sort -t- -k3 -n | tail -1)
  curl -sSL -o dl/cmdline.zip "https://dl.google.com/android/repository/$zip"
  mkdir -p sdk/cmdline-tools && cd sdk/cmdline-tools && python3 -c "import zipfile;zipfile.ZipFile(\"$HOME/android/dl/cmdline.zip\").extractall(\".\")" && mv cmdline-tools latest && chmod +x latest/bin/* && cd ~/android
fi
SM=sdk/cmdline-tools/latest/bin/sdkmanager
yes | $SM --sdk_root=$HOME/android/sdk --licenses >/dev/null 2>&1 || true
$SM --sdk_root=$HOME/android/sdk "platform-tools" "emulator" "system-images/android-34/google_apis/x86_64" > dl/install.log 2>&1 || { tail -5 dl/install.log; exit 1; }
ls sdk
