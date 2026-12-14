package com.axiosozo.preview.mobile.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.rotate
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.axiosozo.preview.mobile.R

/**
 * Two overlapping leaves. Decorative (no semantics); the wordmark carries the name.
 * [cutColor] should match whatever the mark sits on, so the front leaf reads as
 * lying on top of the back one.
 */
@Composable
fun LeafMark(
    modifier: Modifier = Modifier,
    color: Color = MaterialTheme.colorScheme.primary,
    cutColor: Color = MaterialTheme.colorScheme.background,
) {
    Canvas(modifier) {
        val s = size.minDimension
        val base = Offset(size.width / 2f, size.height * 0.94f)

        fun leaf(length: Float): Path = Path().apply {
            val bulge = length * 0.44f
            moveTo(base.x, base.y)
            quadraticTo(base.x - bulge, base.y - length / 2f, base.x, base.y - length)
            quadraticTo(base.x + bulge, base.y - length / 2f, base.x, base.y)
            close()
        }

        rotate(28f, pivot = base) {
            drawPath(leaf(s * 0.76f), color.copy(alpha = 0.45f))
        }
        rotate(-22f, pivot = base) {
            val front = leaf(s * 0.84f)
            drawPath(front, cutColor, style = Stroke(width = s * 0.07f))
            drawPath(front, color)
            drawLine(
                color = cutColor,
                start = Offset(base.x, base.y - s * 0.06f),
                end = Offset(base.x, base.y - s * 0.56f),
                strokeWidth = s * 0.045f,
                cap = StrokeCap.Round,
            )
        }
    }
}

@Composable
fun BrandBar(modifier: Modifier = Modifier) {
    Row(modifier = modifier, verticalAlignment = Alignment.CenterVertically) {
        Row(
            modifier = Modifier
                .weight(1f)
                .semantics(mergeDescendants = true) {},
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            LeafMark(Modifier.size(30.dp))
            Text(
                text = buildAnnotatedString {
                    append("Axio")
                    withStyle(SpanStyle(color = MaterialTheme.colorScheme.primary)) { append("Sozo") }
                },
                style = MaterialTheme.typography.titleLarge.copy(letterSpacing = (-0.3).sp),
                color = MaterialTheme.colorScheme.onBackground,
            )
        }
        DemoBadge()
    }
}

@Composable
fun DemoBadge(modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    Surface(modifier = modifier, shape = CircleShape, color = colors.tertiaryContainer) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 7.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(7.dp),
        ) {
            Box(Modifier.size(7.dp).background(colors.tertiary, CircleShape))
            Text(
                text = stringResource(R.string.demo_badge),
                style = MaterialTheme.typography.labelLarge,
                color = colors.onTertiaryContainer,
            )
        }
    }
}
