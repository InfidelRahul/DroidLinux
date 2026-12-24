plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "dev.ubuntu.desktop"
    compileSdk = 36

    defaultConfig {
        applicationId = "dev.ubuntu.desktop"
        minSdk = 28
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0"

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
            // so ProcessBuilder can exec them directly across Android 9–17.
            useLegacyPackaging = true
        }
    }
}

dependencies {
    // Uses pure Android framework APIs to stay tiny and dependency-free.
}
