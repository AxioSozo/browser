package com.axiosozo.preview.mobile.ui

import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.State
import androidx.compose.runtime.getValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.axiosozo.preview.mobile.R
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min
import kotlin.math.sin

/**
 * Line illustration of a phone and a computer joined by a dotted arc. When
 * [paired] flips, the screens warm to the accent, the dots fill in, the centre
 * badge turns from a cross into a check, and a soft pulse travels the link.
 */
@Composable
fun DesktopScene(paired: Boolean, modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    val isDark = colors.background.luminance() < 0.5f

    val progress by animateFloatAsState(
        targetValue = if (paired) 1f else 0f,
        animationSpec = tween(durationMillis = 700, easing = FastOutSlowInEasing),
        label = "pairProgress",
    )
    // Only animate continuously while paired; the value is read in the draw phase.
    val flow: State<Float>? = if (paired) {
        rememberInfiniteTransition(label = "linkFlow").animateFloat(
            initialValue = -0.2f,
            targetValue = 1.2f,
            animationSpec = infiniteRepeatable(tween(durationMillis = 2400, easing = LinearEasing)),
            label = "flow",
        )
    } else {
        null
    }

    val deviceFill = if (isDark) colors.surfaceContainerHighest else colors.surfaceContainerLowest
    val ink = colors.onSurface.copy(alpha = 0.8f)
    val screenIdle = colors.surfaceVariant
    val screenLive = colors.primaryContainer
    val content = colors.onSurfaceVariant
    val accent = colors.primary
    val onAccent = colors.onPrimary
    val idle = colors.outline
    val ground = colors.outlineVariant

    val description = stringResource(if (paired) R.string.scene_paired_desc else R.string.scene_unpaired_desc)

    Canvas(
        modifier.semantics {
            contentDescription = description
            role = Role.Image
        },
    ) {
        val p = progress
        val stroke = 1.75.dp.toPx()
        val h = size.height
        val sceneW = min(size.width, h * 2.1f)
        val x0 = (size.width - sceneW) / 2f
        val gy = h * 0.9f
        val screenFill = lerp(screenIdle, screenLive, p)
        val contentLine = content.copy(alpha = 0.3f)
        val lineW = 3.dp.toPx()

        // Ground
        drawLine(
            color = ground,
            start = Offset(x0 + sceneW * 0.02f, gy + stroke),
            end = Offset(x0 + sceneW * 0.98f, gy + stroke),
            strokeWidth = 1.dp.toPx(),
            cap = StrokeCap.Round,
        )

        // Phone
        val pw = sceneW * 0.16f
        val ph = min(h * 0.66f, pw * 2.05f)
        val pLeft = x0 + sceneW * 0.06f
        val pTop = gy - ph
        val pr = pw * 0.2f
        drawRoundRect(deviceFill, Offset(pLeft, pTop), Size(pw, ph), CornerRadius(pr))
        drawRoundRect(ink, Offset(pLeft, pTop), Size(pw, ph), CornerRadius(pr), style = Stroke(stroke))
        val pin = pw * 0.1f
        val psTop = pTop + pin * 2f
        val psH = ph - pin * 3f
        drawRoundRect(screenFill, Offset(pLeft + pin, psTop), Size(pw - 2 * pin, psH), CornerRadius(pr * 0.55f))
        drawLine(
            color = ink,
            start = Offset(pLeft + pw * 0.4f, pTop + pin),
            end = Offset(pLeft + pw * 0.6f, pTop + pin),
            strokeWidth = stroke,
            cap = StrokeCap.Round,
        )
        drawCircle(
            color = lerp(contentLine, accent, p),
            radius = pw * 0.1f,
            center = Offset(pLeft + pw / 2f, psTop + psH * 0.2f),
        )
        val pcx = pLeft + pin * 2.2f
        val pcw = pw - pin * 4.4f
        listOf(1f, 0.7f, 0.86f).forEachIndexed { i, frac ->
            val y = psTop + psH * (0.42f + i * 0.13f)
            drawLine(contentLine, Offset(pcx, y), Offset(pcx + pcw * frac, y), strokeWidth = lineW, cap = StrokeCap.Round)
        }

        // Computer
        val mw = sceneW * 0.47f
        val standH = h * 0.15f
        val mh = min(h * 0.6f, mw * 0.64f)
        val mLeft = x0 + sceneW * 0.47f
        val mTop = gy - standH - mh
        val mr = 8.dp.toPx()
        val cx = mLeft + mw / 2f

        val neck = Path().apply {
            moveTo(cx - mw * 0.05f, mTop + mh)
            lineTo(cx + mw * 0.05f, mTop + mh)
            lineTo(cx + mw * 0.08f, gy - stroke)
            lineTo(cx - mw * 0.08f, gy - stroke)
            close()
        }
        drawPath(neck, deviceFill)
        drawPath(neck, ink, style = Stroke(stroke, join = StrokeJoin.Round))
        val baseH = 4.dp.toPx()
        drawRoundRect(ink, Offset(cx - mw * 0.19f, gy - baseH), Size(mw * 0.38f, baseH), CornerRadius(baseH / 2f))

        drawRoundRect(deviceFill, Offset(mLeft, mTop), Size(mw, mh), CornerRadius(mr))
        drawRoundRect(ink, Offset(mLeft, mTop), Size(mw, mh), CornerRadius(mr), style = Stroke(stroke))
        val m = mw * 0.035f
        val sLeft = mLeft + m
        val sTop = mTop + m
        val sW = mw - 2 * m
        val sH = mh - m * 2.8f
        drawRoundRect(screenFill, Offset(sLeft, sTop), Size(sW, sH), CornerRadius(mr * 0.5f))

        // Browser chrome on the monitor
        val dotR = 1.8.dp.toPx()
        val chromeY = sTop + m * 1.5f
        for (i in 0..2) {
            drawCircle(content.copy(alpha = 0.4f), dotR, Offset(sLeft + m * 1.5f + i * dotR * 3.3f, chromeY))
        }
        drawRoundRect(
            color = deviceFill.copy(alpha = 0.85f),
            topLeft = Offset(sLeft + sW * 0.26f, chromeY - m * 0.65f),
            size = Size(sW * 0.5f, m * 1.3f),
            cornerRadius = CornerRadius(m),
        )
        val cTop = sTop + m * 3.2f
        val cBottom = sTop + sH - m
        val corner = CornerRadius(4.dp.toPx())
        drawRoundRect(contentLine.copy(alpha = 0.18f), Offset(sLeft + m, cTop), Size(sW * 0.2f, cBottom - cTop), corner)
        val heroLeft = sLeft + sW * 0.27f
        val heroW = sW * 0.66f
        drawRoundRect(
            color = lerp(content.copy(alpha = 0.16f), accent.copy(alpha = 0.9f), p),
            topLeft = Offset(heroLeft, cTop),
            size = Size(heroW, (cBottom - cTop) * 0.48f),
            cornerRadius = corner,
        )
        listOf(0.9f, 0.6f).forEachIndexed { i, frac ->
            val y = cTop + (cBottom - cTop) * (0.68f + i * 0.24f)
            drawLine(contentLine, Offset(heroLeft, y), Offset(heroLeft + heroW * frac, y), strokeWidth = lineW, cap = StrokeCap.Round)
        }

        // Dotted link on a gentle arc
        val gap = 9.dp.toPx()
        val a = Offset(pLeft + pw + gap, pTop + ph * 0.4f)
        val b = Offset(mLeft - gap, mTop + mh * 0.5f)
        val c = Offset((a.x + b.x) / 2f, min(a.y, b.y) - h * 0.17f)
        fun at(t: Float): Offset {
            val u = 1f - t
            return Offset(
                u * u * a.x + 2 * u * t * c.x + t * t * b.x,
                u * u * a.y + 2 * u * t * c.y + t * t * b.y,
            )
        }
        val mid = at(0.5f)
        val pop = 1f + 0.14f * sin(PI.toFloat() * p)
        val badgeR = 11.dp.toPx() * pop
        val pulse = flow?.value ?: 0f
        val dotCount = 11
        val baseDot = 2.3.dp.toPx()
        for (i in 0 until dotCount) {
            val t = i / (dotCount - 1f)
            val pt = at(t)
            if (hypot(pt.x - mid.x, pt.y - mid.y) < badgeR + 4.dp.toPx()) continue
            val bump = max(0f, 1f - abs(t - pulse) * 5f) * p
            drawCircle(
                color = lerp(idle.copy(alpha = 0.55f), accent, p),
                radius = baseDot * (1f + 0.75f * bump),
                center = pt,
            )
        }

        drawCircle(lerp(deviceFill, accent, p), badgeR, mid)
        drawCircle(lerp(idle, accent, p), badgeR, mid, style = Stroke(stroke))
        val k = badgeR / 11.dp.toPx()
        val crossR = 3.6.dp.toPx() * k
        val iconStroke = 2.dp.toPx()
        if (p < 1f) {
            drawLine(idle, Offset(mid.x - crossR, mid.y - crossR), Offset(mid.x + crossR, mid.y + crossR), iconStroke, StrokeCap.Round, alpha = 1f - p)
            drawLine(idle, Offset(mid.x - crossR, mid.y + crossR), Offset(mid.x + crossR, mid.y - crossR), iconStroke, StrokeCap.Round, alpha = 1f - p)
        }
        if (p > 0f) {
            val u = 1.dp.toPx() * k
            val check = Path().apply {
                moveTo(mid.x - 4.6f * u, mid.y + 0.2f * u)
                lineTo(mid.x - 1.4f * u, mid.y + 3.4f * u)
                lineTo(mid.x + 4.8f * u, mid.y - 3.4f * u)
            }
            drawPath(
                path = check,
                color = onAccent,
                alpha = p,
                style = Stroke(iconStroke, cap = StrokeCap.Round, join = StrokeJoin.Round),
            )
        }
    }
}
