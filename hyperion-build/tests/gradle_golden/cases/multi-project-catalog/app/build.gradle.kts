plugins { java }
repositories { mavenCentral() }
dependencies {
    implementation(project(":core"))
    testImplementation(libs.bundles.testing)
}
