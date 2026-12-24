import org.gradle.internal.os.OperatingSystem
import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

// Release signing material is read from a gitignored keystore.properties at the
// android/ root (see docs/android-packaging.md). It is absent on fresh checkouts
// and on CI without the secret — in that case release builds are produced
// unsigned (and won't install); debug builds are unaffected.
val keystorePropsFile = rootProject.file("keystore.properties")
val keystoreProps = Properties().apply {
    if (keystorePropsFile.exists()) keystorePropsFile.inputStream().use { load(it) }
}

android {
    namespace = "io.github.steeb_k.seedsync"
    compileSdk = 35

    defaultConfig {
        applicationId = "io.github.steeb_k.seedsync"
        // MANAGE_EXTERNAL_STORAGE (All-Files Access) is API 30+, so we target the
        // modern scoped-storage branch and skip the legacy WRITE_EXTERNAL_STORAGE path.
        minSdk = 30
        targetSdk = 35
        // versionCode scheme: MAJOR*10000 + MINOR*100 + PATCH (so 1.2.0 -> 10200),
        // monotonic and decodable. versionName tracks the workspace version.
        versionCode = 1001
        versionName = "0.10.1"
    }

    signingConfigs {
        if (keystorePropsFile.exists()) {
            create("release") {
                storeFile = rootProject.file(keystoreProps.getProperty("storeFile"))
                storePassword = keystoreProps.getProperty("storePassword")
                keyAlias = keystoreProps.getProperty("keyAlias")
                keyPassword = keystoreProps.getProperty("keyPassword")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Sign with the release key when keystore.properties is present;
            // otherwise the APK is left unsigned (won't install — by design).
            if (keystorePropsFile.exists()) {
                signingConfig = signingConfigs.getByName("release")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    buildFeatures {
        compose = true
    }
    // The Rust .so files are produced by cargo-ndk into src/main/jniLibs.
    sourceSets["main"].jniLibs.srcDirs("src/main/jniLibs")
    // UniFFI-generated Kotlin is written into the default source root
    // (src/main/java/uniffi/...) by the uniffiBindgen task, so it compiles like
    // any other source without dynamic generated-source registration.

    packaging {
        // iroh/quinn ship a single .so each; nothing to dedupe, but keep licenses tidy.
        resources.excludes += "/META-INF/{AL2.0,LGPL2.1}"
    }
}

/**
 * The version of `rustls-platform-verifier-android` in Cargo.lock. A ValueSource
 * so Gradle's configuration cache notices when the lockfile changes.
 */
abstract class RustlsVersion : ValueSource<String, RustlsVersion.Params> {
    interface Params : ValueSourceParameters {
        val lockFile: RegularFileProperty
    }

    companion object {
        const val CRATE_NAME = "rustls-platform-verifier-android"
    }

    override fun obtain(): String {
        val lines = parameters.lockFile.get().asFile.readLines()
        val nameIdx = lines.indexOfFirst { it.trim() == "name = \"$CRATE_NAME\"" }
        val version = if (nameIdx < 0) null else lines.drop(nameIdx + 1)
            .firstOrNull { it.trimStart().startsWith("version = ") }
            ?.substringAfter('"', "")
            ?.substringBefore('"', "")
            ?.takeIf { it.isNotEmpty() }
        return version ?: error("$CRATE_NAME not found in Cargo.lock")
    }
}

val rustlsPlatformVerifierVersion = providers.of(RustlsVersion::class.java) {
    parameters.lockFile.set(layout.projectDirectory.file("../../Cargo.lock"))
}

dependencies {
    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.8.7")
    implementation("androidx.lifecycle:lifecycle-service:2.8.7")
    implementation("androidx.activity:activity-compose:1.9.3")

    val composeBom = platform("androidx.compose:compose-bom:2024.10.01")
    implementation(composeBom)
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.8.7")

    implementation("androidx.work:work-runtime-ktx:2.10.0")

    // QR scanning for "add existing share" (camera -> key). Standalone (no Play
    // Services), fits the sideload/F-Droid distribution.
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")

    // Required at runtime by the UniFFI-generated Kotlin bindings.
    implementation("net.java.dev.jna:jna:5.15.0@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")

    // Kotlin support class that the Rust rustls-platform-verifier calls back into
    // for Android trust-store validation (iroh relay TLS). It comes from the
    // rustls Maven repo wired up in settings.gradle.kts, at whatever version of
    // `rustls-platform-verifier-android` Cargo.lock holds: the two halves have to
    // match, or the Rust side calls into a class that is not the one it expects.
    implementation("org.rustls:rustls-platform-verifier:${rustlsPlatformVerifierVersion.get()}")

    debugImplementation("androidx.compose.ui:ui-tooling")
    implementation("androidx.compose.ui:ui-tooling-preview")
}

// ---------------------------------------------------------------------------
// Rust build: compile crates/seed-mobile to per-ABI .so via cargo-ndk, then
// generate the UniFFI Kotlin bindings from the built library.
// ---------------------------------------------------------------------------

val workspaceRoot = rootProject.projectDir.parentFile // android/ -> repo root
val jniLibsDir = file("src/main/jniLibs")
// Generated UniFFI Kotlin is written under the default source root so it
// compiles without dynamic generated-source registration (which AGP+Kotlin
// wire inconsistently). The uniffi/ subtree is gitignored — it is regenerated
// by the uniffiBindgen task on every build.
val uniffiOutDir = layout.projectDirectory.dir("src/main/java")

// ABIs to build, mapped to their Rust target triples. arm64 is primary (modern
// phones); armeabi-v7a for older 32-bit devices; x86_64 for the emulator.
val abiToTriple = mapOf(
    "arm64-v8a" to "aarch64-linux-android",
    "armeabi-v7a" to "armv7-linux-androideabi",
    "x86_64" to "x86_64-linux-android",
)

fun cargo(vararg args: String): List<String> =
    if (OperatingSystem.current().isWindows)
        listOf("cmd", "/c", "cargo", *args)
    else
        listOf("cargo", *args)

// Build (without cargo-ndk's `-o`, which over-copies intermediate dependency
// dylibs from deps/) then copy only the self-contained libseed_mobile.so per ABI.
val cargoNdkBuild by tasks.registering(Exec::class) {
    group = "rust"
    description = "Cross-compile seed-mobile to Android .so via cargo-ndk"
    workingDir = workspaceRoot
    // NDK location: resolved from ANDROID_NDK_HOME / a gradle property; cargo-ndk
    // also auto-detects the SDK's ndk/ dir when ANDROID_HOME is set.
    val ndk = (findProperty("ndkDir") as String?) ?: System.getenv("ANDROID_NDK_HOME")
    if (ndk != null) environment("ANDROID_NDK_HOME", ndk)

    val abiArgs = abiToTriple.keys.flatMap { listOf("-t", it) }
    commandLine(
        cargo(
            "ndk",
            *abiArgs.toTypedArray(),
            "build", "--release", "-p", "seed-mobile"
        )
    )
    doLast {
        abiToTriple.forEach { (abi, triple) ->
            val built = File(workspaceRoot, "target/$triple/release/libseed_mobile.so")
            val destDir = File(jniLibsDir, abi).apply { mkdirs() }
            built.copyTo(File(destDir, "libseed_mobile.so"), overwrite = true)
        }
    }
}

// Build the host cdylib so the binding generator can read it. UniFFI's
// `--library` metadata extraction can't parse a foreign-arch (Android) .so on a
// Windows host, and UniFFI metadata is platform-independent anyway — the Kotlin
// generated from the host library is identical to what the Android .so would
// yield, and the runtime checksum guards still match since both are built from
// the same source + UniFFI version.
val cargoHostBuild by tasks.registering(Exec::class) {
    group = "rust"
    description = "Build the host seed-mobile cdylib for UniFFI binding generation"
    workingDir = workspaceRoot
    // Release profile on purpose: the binding generator only reads UniFFI
    // metadata, which is identical in either profile, and a debug build of the
    // whole seed-core stack costs ~8 GB of target/ next to the release build the
    // MSI/tarball steps already produced (the 0.7.4 release ran out of disk on
    // exactly this step).
    //
    // ...but NOT stripped. The workspace release profile has `strip = true`,
    // and on Linux/macOS that empties the ELF/Mach-O symbol table, which is
    // exactly where uniffi-bindgen 0.28 looks for the UNIFFI_META_* metadata
    // (a Windows DLL keeps its export table, which is why this only ever
    // failed on the Linux CI runner: the generator ran, wrote nothing, and
    // Kotlin then failed on `Unresolved reference 'uniffi'`). The override
    // applies to this crate's link step only; rlibs are unaffected.
    environment("CARGO_PROFILE_RELEASE_STRIP", "none")
    commandLine(cargo("build", "-p", "seed-mobile", "--lib", "--release"))
}

val hostLibName = when {
    OperatingSystem.current().isWindows -> "seed_mobile.dll"
    OperatingSystem.current().isMacOsX -> "libseed_mobile.dylib"
    else -> "libseed_mobile.so"
}

val uniffiBindgen by tasks.registering(Exec::class) {
    group = "rust"
    description = "Generate Kotlin UniFFI bindings from the host seed-mobile library"
    dependsOn(cargoHostBuild)
    workingDir = workspaceRoot
    val hostLib = File(workspaceRoot, "target/release/$hostLibName")
    val outDir = uniffiOutDir.asFile
    doFirst { outDir.mkdirs() }
    // Same profile override as cargoHostBuild: `cargo run --features bindgen`
    // re-links the cdylib with the extra feature, and it must not be stripped
    // either, or the generator reads an empty symbol table (see above).
    environment("CARGO_PROFILE_RELEASE_STRIP", "none")
    commandLine(
        cargo(
            "run", "--release", "-p", "seed-mobile", "--features", "bindgen", "--bin", "uniffi-bindgen", "--",
            "generate", "--library", hostLib.absolutePath,
            "--language", "kotlin", "--out-dir", outDir.absolutePath
        )
    )
}

// Wire the Rust build ahead of Kotlin compilation/packaging: bindgen produces
// the Kotlin sources, cargoNdkBuild produces the per-ABI .so into jniLibs.
tasks.named("preBuild") {
    dependsOn(uniffiBindgen, cargoNdkBuild)
}
