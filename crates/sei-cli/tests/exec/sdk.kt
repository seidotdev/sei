// An application in Kotlin: pair, ask, be refused, and follow. Prints the ids of the events it saw.
import kotlinx.coroutines.runBlocking
import uniffi.sei_client.*

/** Read the example of a notice. */
fun notices() {
    val of = java.io.File(System.getenv("PUSH_EXAMPLE")).readLines().associate { it.substringBefore(' ') to it.substringAfter(' ') }
    fun text(name: String) =
        java.util.Base64.getEncoder().encodeToString(of[name]!!.chunked(2).map { it.toInt(16).toByte() }.toByteArray())
    fun open(key: String, registration: String) =
        openNotice(key, text("space_signing_public"), registration, text("sealed"))
    val (key, registration) = Pair(text("push_private"), of["registration"]!!)
    check(open(key, registration) == of["text"]) { "it reads something else" }
    check(runCatching { open(newPushKey().privateKey, registration) }.isFailure) { "another phone read it" }
    check(runCatching { open(key, "another") }.isFailure) { "it is for any registration" }
}

fun main(args: Array<String>) = runBlocking {
    notices()
    val (dir, link, session) = args
    pair(dir, link, "work", "app", DeviceKind.ANDROID)
    check(paired(dir) == listOf("work")) { "it was not remembered" }
    SeiClient(dir, "work").use { client ->
        try {
            client.call("project.add", "{}", null)
            error("it was not refused")
        } catch (e: Exception.Refused) {
            check(e.code == "SCOPE_FORBIDDEN" && e.why.isNotEmpty()) { e.code }
        }
        client.http("GET", "/ag-ui/capabilities", mapOf(), byteArrayOf()).use { answer ->
            var about = ""
            while (true) about += (answer.next() ?: break).decodeToString()
            check(answer.status().toInt() == 200 && "project.list" in about) { about }
        }
        val seen = mutableListOf<String>()
        var stopped = false
        client.follow(session, null).use { following ->
            while (true) {
                when (val next = following.next() ?: break) {
                    is SeiSeen.Event -> seen += Regex("\"id\":\"([^\"]+)\"").find(next.event)!!.groupValues[1]
                    is SeiSeen.Text -> if (!stopped && "Applying migration 3" in next.text) {
                        stopped = true
                        val message = """{ "target": "$session", "content": "then test it" }"""
                        val key = newKey()
                        repeat(2) { client.call("agent.send", message, key) }
                        client.call("session.stop", """{ "session_id": "$session" }""", null)
                    }
                    is SeiSeen.Settled -> check(next.status == "idle") { next.status }
                    else -> {}
                }
            }
        }
        println(seen.joinToString("\",\"", "[\"", "\"]"))
    }
}
