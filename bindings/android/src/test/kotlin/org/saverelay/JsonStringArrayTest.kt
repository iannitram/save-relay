package org.saverelay

fun main() {
    // No build ids give null, which the C interface reads as "expect nothing".
    check(jsonStringArray(null) == null) { "null must give null" }
    check(jsonStringArray(emptyList()) == null) { "empty must give null" }

    // Every character that needs escaping, and a control character below U+0020.
    val buildId = "line\nbreak\ttab\rreturn\\backslash\"quote\u0001ctrl\u0008bs\u000Cff"
    val expected =
        "[\"line\\nbreak\\ttab\\rreturn\\\\backslash\\\"quote\\u0001ctrl\\bbs\\u000cff\"]"
    val actual = jsonStringArray(listOf(buildId))
    check(actual == expected) { "expected $expected, got $actual" }

    // Several ids keep their order under the comma separator.
    check(jsonStringArray(listOf("a", "b")) == "[\"a\",\"b\"]") { "two ids" }

    // Characters at or above U+0020 that JSON does not escape stay as they are.
    check(jsonStringArray(listOf("plain id 1.2.3")) == "[\"plain id 1.2.3\"]") { "plain id" }

    println("ok")
}
