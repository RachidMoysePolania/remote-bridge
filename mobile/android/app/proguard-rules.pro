# Keep JNI bridge methods called from Rust libmobile_core.so
-keep class com.remotebridge.mobile.NativeBridge {
    native <methods>;
}
