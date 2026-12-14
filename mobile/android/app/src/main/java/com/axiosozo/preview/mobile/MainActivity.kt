package com.axiosozo.preview.mobile

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import com.axiosozo.preview.mobile.pairing.PairingViewModel
import com.axiosozo.preview.mobile.ui.HomeScreen
import com.axiosozo.preview.mobile.ui.PairDialog
import com.axiosozo.preview.mobile.ui.PreviewScreen
import com.axiosozo.preview.mobile.ui.theme.AxioSozoTheme

class MainActivity : ComponentActivity() {
    private val pairing: PairingViewModel by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            AxioSozoTheme {
                App(pairing)
            }
        }
    }
}

private enum class Screen { Home, Preview }

@Composable
private fun App(pairing: PairingViewModel) {
    var screen by rememberSaveable { mutableStateOf(Screen.Home) }
    var pairDialogOpen by rememberSaveable { mutableStateOf(false) }

    Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
        AnimatedContent(
            targetState = screen,
            transitionSpec = {
                val forward = targetState == Screen.Preview
                (fadeIn(tween(240, delayMillis = 40)) +
                    slideInHorizontally(tween(280)) { width -> if (forward) width / 12 else -width / 12 })
                    .togetherWith(fadeOut(tween(160)))
            },
            label = "screen",
        ) { target ->
            when (target) {
                Screen.Home -> HomeScreen(
                    paired = pairing.paired,
                    onPair = { pairDialogOpen = true },
                    onUnpair = pairing::unpair,
                    onOpenPreview = { screen = Screen.Preview },
                )
                Screen.Preview -> PreviewScreen(onBack = { screen = Screen.Home })
            }
        }
    }

    if (pairDialogOpen) {
        PairDialog(
            onSubmit = pairing::submit,
            onPaired = {
                pairDialogOpen = false
                screen = Screen.Home
            },
            onDismiss = { pairDialogOpen = false },
        )
    }
}
