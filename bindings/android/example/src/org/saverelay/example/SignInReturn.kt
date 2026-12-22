package org.saverelay.example

import android.app.Activity
import android.content.Intent
import android.os.Bundle

/**
 * The harness's only activity a browser can open (#388): the return link of a sign-in. It hands the
 * link's `Uri`, and nothing else from the intent, to the [CheckActivity] that is waiting, then
 * finishes (`docs/android.md`, "Return through a separate activity").
 */
class SignInReturn : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val link = intent?.data
        if (link != null) {
            val back = Intent(this, CheckActivity::class.java)
                .setData(link)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            startActivity(back)
        }
        finish()
    }
}
