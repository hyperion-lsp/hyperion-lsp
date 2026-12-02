plugins { java }
repositories { mavenCentral() }
dependencies {
    // alpha 1.0 brings beta 1.0. The constraint raises beta to 1.5 and adds
    // no dependency of its own: gamma stays off the classpath.
    implementation("com.example:alpha:1.0")
    constraints {
        implementation("com.example:beta:1.5")
        implementation("com.example:gamma:1.0")
    }
}
