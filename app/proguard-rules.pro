# JNA rules required by UniFFI Kotlin bindings
-keep class com.sun.jna.** { *; }
-keep class * implements com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure { public *; }
-keepclassmembers class * extends com.sun.jna.Union { public *; }
-keep interface com.sun.jna.** { *; }
-dontwarn java.awt.**
-dontwarn javax.swing.**

# Keep UniFFI generated bindings and library interfaces
-keep class com.docsview.core.** { *; }
-keep class uniffi.** { *; }
