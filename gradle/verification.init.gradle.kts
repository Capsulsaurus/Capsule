// Loaded only by `mise run gradle-checksums`. Android's aapt2 is one artifact per host, and Gradle
// writes the checksum of what it resolves, which is this host's alone. This task resolves all
// three, or a build on another host would be refused. aapt2 shares a version with aapt2-proto,
// which the Android plugin brings to the build classpath.
gradle.beforeProject {
    if (path == ":android") {
        tasks.register("resolveAapt2ForEveryHost") {
            doLast {
                val version =
                    rootProject.buildscript.configurations
                        .getByName("classpath")
                        .resolvedConfiguration
                        .resolvedArtifacts
                        .single { it.name == "aapt2-proto" }
                        .moduleVersion.id.version
                for (host in listOf("linux", "osx", "windows")) {
                    val aapt2 = project.dependencies.create("com.android.tools.build:aapt2:$version:$host")
                    project.configurations.detachedConfiguration(aapt2).resolve()
                }
            }
        }
    }
}
