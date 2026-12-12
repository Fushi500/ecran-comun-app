import javax.inject.Inject
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// Build identity, as for the Rust binaries (crates/ec-core/build.rs): a release build sets
// EC_BUILD (the build number N, the count of first-parent commits on main) and EC_COMMIT
// (the short commit); a developer build sets neither. N is the APK's versionCode, so every
// release installs over the one before.
val ecBuild = providers.environmentVariable("EC_BUILD").orNull?.takeIf { it.isNotBlank() }
val ecCommit = providers.environmentVariable("EC_COMMIT").orNull?.takeIf { it.isNotBlank() }
val ecVersionCode: Int = when {
    ecBuild == null && ecCommit == null -> 1
    ecBuild == null || ecCommit == null ->
        throw GradleException("set both EC_BUILD and EC_COMMIT for a release build, or neither")
    else -> ecBuild.toIntOrNull()?.takeIf { it in 1..2_100_000_000 }
        ?: throw GradleException("EC_BUILD must be a positive build number, got \"$ecBuild\"")
}
val ecVersionName: String = if (ecCommit == null) {
    "0.1.0+dev"
} else {
    if (ecCommit.length !in 7..40 || !ecCommit.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }) {
        throw GradleException("EC_COMMIT must be a short commit hash, got \"$ecCommit\"")
    }
    "0.1.0+b$ecVersionCode.${ecCommit.take(7)}"
}

// Every APK must be signed with the same key, or Android refuses it as an update. The
// debug keystore by default; EC_ANDROID_KEYSTORE names it explicitly (the release machine
// sets it, so a changed home folder cannot switch keys).
val ecKeystore = providers.environmentVariable("EC_ANDROID_KEYSTORE").orNull?.takeIf { it.isNotBlank() }?.let { path ->
    file(path).also {
        if (!it.isFile) throw GradleException("EC_ANDROID_KEYSTORE names no file: $path")
    }
}

android {
    namespace = "app.ecrancomun"
    compileSdk = 36
    // Same NDK as scripts/android/build-rust.sh; lets AGP strip the Rust library's symbols.
    ndkVersion = "28.2.13676358"

    // The public source archive has a comment-only release key. Do not
    // offer a server URL or schedule checks in a manual-update build.
    val hasReleaseKey = providers.fileContents(rootProject.layout.projectDirectory.file("../assets/release-key.pub"))
        .asText.get().lineSequence().any { it.isNotBlank() && !it.trimStart().startsWith("#") }

    defaultConfig {
        buildConfigField("boolean", "HAS_RELEASE_KEY", hasReleaseKey.toString())
        applicationId = "app.ecrancomun"
        minSdk = 29
        targetSdk = 36
        versionCode = ecVersionCode
        versionName = ecVersionName
        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    if (ecKeystore != null) {
        signingConfigs {
            getByName("debug") {
                storeFile = ecKeystore
                storePassword = "android"
                keyAlias = "androiddebugkey"
                keyPassword = "android"
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    buildFeatures {
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    // The Rust library is stored uncompressed and 16 KB aligned (the AGP default; no
    // legacy packaging), so it maps straight from the APK on 16 KB page devices.
    packaging {
        jniLibs {
            useLegacyPackaging = false
        }
    }

    lint {
        abortOnError = true
        checkReleaseBuilds = false
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

/**
 * The setups menu is the desktop app's plain web UI (`crates/ec-app/ui/`, no build step),
 * copied as is into generated assets under `ui/`; nothing is committed twice. One task per
 * variant, so each variant's generated directory is its own.
 */
abstract class CopyMenuUi @Inject constructor(private val files: FileSystemOperations) : DefaultTask() {
    @get:InputDirectory
    @get:PathSensitive(PathSensitivity.RELATIVE)
    abstract val source: DirectoryProperty

    @get:OutputDirectory
    abstract val outputDir: DirectoryProperty

    @TaskAction
    fun copy() {
        files.sync {
            from(source)
            into(outputDir.dir("ui"))
        }
    }
}

androidComponents {
    onVariants { variant ->
        val copy = tasks.register<CopyMenuUi>("copy${variant.name.replaceFirstChar { it.uppercase() }}MenuUi") {
            source.set(rootProject.layout.projectDirectory.dir("../crates/ec-app/ui"))
        }
        variant.sources.assets?.addGeneratedSourceDirectory(copy, CopyMenuUi::outputDir)
    }
}

dependencies {
    // WebViewAssetLoader: the menu's pages come from the app's assets over https, never file://.
    implementation("androidx.webkit:webkit:1.14.0")
    // "Scan QR" in "Pair a host": CameraX for the preview and frames, ZXing (Apache-2.0) to
    // read the code on the device; no Play services. No camera-view: it brings camera-video,
    // media3, Guava and appcompat (+12 MB on the unminified APK) for one preview surface.
    implementation("androidx.camera:camera-camera2:1.7.0")
    implementation("androidx.camera:camera-lifecycle:1.7.0")
    implementation("com.google.zxing:core:3.5.4")
    testImplementation("junit:junit:4.13.2")
    // The local JVM's android.jar stubs cannot parse GitHub release fixtures.
    testImplementation("com.vaadin.external.google:android-json:0.0.20131108.vaadin1")
}
