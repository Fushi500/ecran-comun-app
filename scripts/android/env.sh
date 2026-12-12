# Sourced by the Android build scripts. Paths come from, in order: the caller's environment,
# the git-ignored scripts/android/env.local.sh (machine-specific), then the usual defaults.
# Expects $root (the repository root).

_ec_vars="JAVA_HOME ANDROID_HOME GRADLE_USER_HOME ANDROID_NDK_HOME"
for _ec_v in $_ec_vars; do
  eval "_ec_caller_$_ec_v=\${$_ec_v:-}"
done
if [ -f "$root/scripts/android/env.local.sh" ]; then
  # shellcheck source=/dev/null
  . "$root/scripts/android/env.local.sh"
fi
for _ec_v in $_ec_vars; do
  eval "_ec_c=\$_ec_caller_$_ec_v"
  if [ -n "$_ec_c" ]; then
    eval "$_ec_v=\$_ec_c"
  fi
  eval "_ec_val=\${$_ec_v:-}"
  if [ -n "$_ec_val" ]; then
    export "${_ec_v?}"
  fi
done
unset _ec_vars _ec_v _ec_c _ec_val

export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/28.2.13676358}"
