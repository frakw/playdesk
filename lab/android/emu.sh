#!/bin/sh
# Start the emulator headless with KVM and wait for boot
export JAVA_HOME=$HOME/android/jdk ANDROID_HOME=$HOME/android/sdk ANDROID_SDK_ROOT=$HOME/android/sdk ANDROID_AVD_HOME=$HOME/android/avd
export PATH=$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$PATH
mkdir -p $ANDROID_AVD_HOME
[ -d $ANDROID_AVD_HOME/lab34.avd ] || echo no | $ANDROID_HOME/cmdline-tools/latest/bin/avdmanager create avd -n lab34 -k "system-images;android-34;google_apis;x86_64" -d pixel_6 >/dev/null
adb start-server >/dev/null 2>&1
if ! adb devices | grep -q emulator; then
  nohup emulator -avd lab34 -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect -no-snapshot-save > ~/android/emu.log 2>&1 &
fi
timeout 300 adb wait-for-device || { echo "no device"; tail -20 ~/android/emu.log; exit 1; }
n=0; until [ "$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d "\r")" = 1 ]; do n=$((n+1)); [ $n -le 60 ] || { echo "boot timeout"; tail -20 ~/android/emu.log; exit 1; }; sleep 5; done
echo booted
