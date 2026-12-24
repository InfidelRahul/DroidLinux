plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "dev.ubuntu.desktop"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.ubuntu.desktop"
        minSdk = 28
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0-phase0"

        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    packaging {
        jniLibs {
            // Guarantee lib*.so executables are extracted to nativeLibraryDir
            // so ProcessBuilder can exec them directly across Android 9–16+.
            useLegacyPackaging = true
        }
    }
}

dependencies {
    // Phase 0 wrapper uses pure Android SDK APIs to stay tiny and dependency-free.
}
