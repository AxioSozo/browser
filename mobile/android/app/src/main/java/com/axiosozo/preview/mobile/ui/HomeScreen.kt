package com.axiosozo.preview.mobile.ui

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.axiosozo.preview.mobile.R

private val ButtonHeight = 56.dp

@Composable
fun HomeScreen(
    paired: Boolean,
    onPair: () -> Unit,
    onUnpair: () -> Unit,
    onOpenPreview: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Column(
        modifier = Modifier
            .fillMaxSize()
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal))
            .verticalScroll(rememberScrollState())
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Bottom)),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Column(
            modifier = Modifier
                .widthIn(max = 560.dp)
                .fillMaxWidth()
                .padding(horizontal = 24.dp, vertical = 12.dp),
        ) {
            BrandBar(Modifier.fillMaxWidth().heightIn(min = 48.dp))

            Spacer(Modifier.height(36.dp))
            Text(
                text = stringResource(R.string.home_title),
                style = MaterialTheme.typography.displaySmall,
                color = colors.onBackground,
                modifier = Modifier.semantics { heading() },
            )
            Spacer(Modifier.height(6.dp))
            Text(
                text = stringResource(R.string.home_subtitle),
                style = MaterialTheme.typography.bodyLarge,
                color = colors.onSurfaceVariant,
            )

            Spacer(Modifier.height(24.dp))
            SceneCard(paired)

            Spacer(Modifier.height(28.dp))
            if (paired) {
                FilledTonalButton(
                    onClick = onUnpair,
                    modifier = Modifier.fillMaxWidth().heightIn(min = ButtonHeight),
                ) { Text(stringResource(R.string.action_unpair), style = MaterialTheme.typography.labelLarge) }
            } else {
                Button(
                    onClick = onPair,
                    modifier = Modifier.fillMaxWidth().heightIn(min = ButtonHeight),
                ) { Text(stringResource(R.string.action_pair), style = MaterialTheme.typography.labelLarge) }
            }
            Spacer(Modifier.height(12.dp))
            OutlinedButton(
                onClick = onOpenPreview,
                modifier = Modifier.fillMaxWidth().heightIn(min = ButtonHeight),
                border = BorderStroke(1.dp, colors.outline.copy(alpha = 0.6f)),
            ) { Text(stringResource(R.string.action_preview), style = MaterialTheme.typography.labelLarge) }
            Spacer(Modifier.height(12.dp))
        }
    }
}

@Composable
private fun SceneCard(paired: Boolean) {
    val colors = MaterialTheme.colorScheme
    val isDark = colors.background.luminance() < 0.5f
    Surface(
        shape = RoundedCornerShape(28.dp),
        color = if (isDark) colors.surfaceContainerLow else colors.surfaceContainerLowest,
        border = BorderStroke(1.dp, colors.outlineVariant),
    ) {
        Column {
            DesktopScene(
                paired = paired,
                modifier = Modifier
                    .fillMaxWidth()
                    .height(196.dp)
                    .padding(horizontal = 16.dp, vertical = 18.dp),
            )
            HorizontalDivider(color = colors.outlineVariant.copy(alpha = 0.7f))
            StatusRow(paired, Modifier.padding(horizontal = 20.dp, vertical = 16.dp))
        }
    }
}

@Composable
private fun StatusRow(paired: Boolean, modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    val dot by animateColorAsState(if (paired) colors.primary else colors.outline, tween(500), label = "statusDot")
    Row(
        modifier = modifier
            .fillMaxWidth()
            .semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite },
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Box(
            modifier = Modifier.size(20.dp).background(dot.copy(alpha = 0.18f), CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            Box(Modifier.size(9.dp).background(dot, CircleShape))
        }
        Column(Modifier.weight(1f)) {
            Text(
                text = stringResource(if (paired) R.string.status_paired else R.string.status_unpaired),
                style = MaterialTheme.typography.titleMedium,
                color = colors.onSurface,
            )
            Text(
                text = stringResource(R.string.status_detail),
                style = MaterialTheme.typography.bodyMedium,
                color = colors.onSurfaceVariant,
            )
        }
    }
}
