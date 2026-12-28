rootProject.name = "Capsule"
enableFeaturePreview("TYPESAFE_PROJECT_ACCESSORS")

pluginManagement {
    repositories {
        google {
            mavenContent {
                includeGroupAndSubgroups("androidx")
                includeGroupAndSubgroups("com.android")
                includeGroupAndSubgroups("com.google")
            }
        }
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositories {
        google {
            mavenContent {
                includeGroupAndSubgroups("androidx")
                includeGroupAndSubgroups("com.android")
                includeGroupAndSubgroups("com.google")
            }
        }
        mavenCentral()
    }
}

//plugins {
//    id("org.gradle.toolchains.foojay-resolver-convention") version "0.10.0"
//}

include(":android")
project(":android").projectDir = file("capsule-android")
include(":core")
project(":core").projectDir = file("capsule-core-kotlin")
// The responsiveness parity benchmark: a Macrobenchmark test APK that drives `:android`'s
// `benchmark` build and the platform photo app on a physical device (`mise run bench-apps`).
include(":benchmark")
project(":benchmark").projectDir = file("capsule-android/benchmark")
// `capsule-cli` and `capsule-desktop` are Rust crates with no Gradle build, so neither is included.
