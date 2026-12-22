import org.gradle.api.tasks.Exec
import java.io.File

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
}

val rustDir = rootProject.file("rust")
val jniLibsOut = layout.buildDirectory.dir("generated/jniLibs")
val uniffiOut = layout.buildDirectory.dir("generated/source/uniffi/kotlin")

val cargoHomeBin = File(System.getProperty("user.home"), ".cargo/bin").absolutePath
val mingwBin = "C:\\MinGW\\bin"
val basePath = System.getenv("PATH").orEmpty()
val rustPath = listOf(cargoHomeBin, mingwBin, basePath)
    .filter { it.isNotBlank() }
    .joinToString(File.pathSeparator)
val cargoExe = File(cargoHomeBin, if (System.getProperty("os.name").startsWith("Windows")) "cargo.exe" else "cargo").absolutePath

android {
    namespace = "com.docsview.app"
    compileSdk = 36
    ndkVersion = "28.2.13676358"

    defaultConfig {
        applicationId = "com.docsview.app"
        minSdk = 26
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
    }

    splits {
        abi {
            isEnable = true
            reset()
            include("arm64-v8a", "x86_64")
            isUniversalApk = true
        }
    }

    buildTypes {
        debug {
            applicationIdSuffix = ".debug"
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            // Local debug signing so release APKs can be installed directly via adb for phone measurements.
            signingConfig = signingConfigs.getByName("debug")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }

    sourceSets {
        getByName("main") {
            jniLibs.srcDir(jniLibsOut)
            kotlin.srcDir(uniffiOut)
        }
    }

    packaging {
        jniLibs {
            // Keep .so uncompressed for 16 KB page alignment & direct mmap on Android 15+.
            useLegacyPackaging = false
        }
        resources {
            excludes += setOf(
                "/META-INF/{AL2.0,LGPL2.1}",
                "META-INF/*.kotlin_module",
            )
        }
    }
}

val buildRustAndroid = tasks.register<Exec>("buildRustAndroid") {
    workingDir = rustDir
    inputs.dir(rustDir.resolve("docs_core/src"))
    inputs.file(rustDir.resolve("docs_core/Cargo.toml"))
    inputs.file(rustDir.resolve("docs_core/uniffi.toml"))
    inputs.file(rustDir.resolve("Cargo.toml"))
    outputs.dir(jniLibsOut)

    doFirst {
        val ndkDir = android.ndkDirectory.absolutePath
        environment("ANDROID_NDK_HOME", ndkDir)
        environment("ANDROID_NDK_ROOT", ndkDir)
        environment("PATH", rustPath)
        jniLibsOut.get().asFile.mkdirs()
    }

    commandLine(
        cargoExe, "ndk",
        "--platform", "26",
        "-t", "arm64-v8a",
        "-t", "x86_64",
        "-o", jniLibsOut.get().asFile.absolutePath,
        "build",
        "-p", "docs_core",
        "--release",
    )
}

val generateUniFfiBindings = tasks.register<Exec>("generateUniFfiBindings") {
    dependsOn(buildRustAndroid)
    workingDir = rustDir
    inputs.dir(rustDir.resolve("docs_core/src"))
    inputs.file(rustDir.resolve("docs_core/Cargo.toml"))
    inputs.file(rustDir.resolve("docs_core/uniffi.toml"))
    inputs.dir(rustDir.resolve("uniffi-bindgen/src"))
    outputs.dir(uniffiOut)

    doFirst {
        environment("PATH", rustPath)
        val outDir = uniffiOut.get().asFile
        if (outDir.exists()) outDir.deleteRecursively()
        outDir.mkdirs()
    }

    commandLine(
        cargoExe, "run",
        "--bin", "uniffi-bindgen",
        "--release",
        "--",
        "generate",
        "--language", "kotlin",
        "--out-dir", uniffiOut.get().asFile.absolutePath,
        "--no-format",
        "src:docs_core",
    )
}

tasks.named("preBuild") {
    dependsOn(generateUniFfiBindings)
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.recyclerview)
    implementation(libs.jna) {
        artifact {
            type = "aar"
        }
    }
    testImplementation(libs.junit)
}
