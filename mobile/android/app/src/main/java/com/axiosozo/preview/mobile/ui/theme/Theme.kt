package com.axiosozo.preview.mobile.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp

private val LightColors = lightColorScheme(
    primary = Color(0xFF17634E),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFD3EEE1),
    onPrimaryContainer = Color(0xFF0A3A2C),
    secondary = Color(0xFF4E6258),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFE2EAE4),
    onSecondaryContainer = Color(0xFF1B2A23),
    tertiary = Color(0xFF85592B),
    onTertiary = Color(0xFFFFFFFF),
    tertiaryContainer = Color(0xFFF5E6D1),
    onTertiaryContainer = Color(0xFF4A2E10),
    background = Color(0xFFF8F8F4),
    onBackground = Color(0xFF18201C),
    surface = Color(0xFFF8F8F4),
    onSurface = Color(0xFF18201C),
    surfaceVariant = Color(0xFFE5E8E1),
    onSurfaceVariant = Color(0xFF555E58),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF3F4EF),
    surfaceContainer = Color(0xFFEEF0EA),
    surfaceContainerHigh = Color(0xFFE9EBE4),
    surfaceContainerHighest = Color(0xFFE3E6DE),
    outline = Color(0xFF858E87),
    outlineVariant = Color(0xFFD6DAD2),
    error = Color(0xFFB3261E),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFF9DEDC),
    onErrorContainer = Color(0xFF410E0B),
)

private val DarkColors = darkColorScheme(
    primary = Color(0xFF95E0BC),
    onPrimary = Color(0xFF00382A),
    primaryContainer = Color(0xFF1B4A3B),
    onPrimaryContainer = Color(0xFFB8F2D6),
    secondary = Color(0xFFB3CBBE),
    onSecondary = Color(0xFF1F342C),
    secondaryContainer = Color(0xFF2A3A33),
    onSecondaryContainer = Color(0xFFD1E6DA),
    tertiary = Color(0xFFEFC48F),
    onTertiary = Color(0xFF452B0C),
    tertiaryContainer = Color(0xFF4A3420),
    onTertiaryContainer = Color(0xFFFBE2C3),
    background = Color(0xFF121916),
    onBackground = Color(0xFFE2E7E3),
    surface = Color(0xFF121916),
    onSurface = Color(0xFFE2E7E3),
    surfaceVariant = Color(0xFF2A322E),
    onSurfaceVariant = Color(0xFFB8C2BC),
    surfaceContainerLowest = Color(0xFF0D1310),
    surfaceContainerLow = Color(0xFF18201C),
    surfaceContainer = Color(0xFF1C2521),
    surfaceContainerHigh = Color(0xFF232C28),
    surfaceContainerHighest = Color(0xFF2B3531),
    outline = Color(0xFF85908A),
    outlineVariant = Color(0xFF37413C),
    error = Color(0xFFF2B8B5),
    onError = Color(0xFF601410),
    errorContainer = Color(0xFF8C1D18),
    onErrorContainer = Color(0xFFF9DEDC),
)

// Native (system) type throughout; only weights and tracking are tuned.
private val Base = Typography()
private val AppTypography = Base.copy(
    displaySmall = Base.displaySmall.copy(fontWeight = FontWeight.SemiBold, letterSpacing = (-0.6).sp),
    headlineSmall = Base.headlineSmall.copy(fontWeight = FontWeight.SemiBold, letterSpacing = (-0.2).sp),
    titleLarge = Base.titleLarge.copy(fontWeight = FontWeight.SemiBold, letterSpacing = (-0.2).sp),
    titleMedium = Base.titleMedium.copy(fontWeight = FontWeight.SemiBold),
    labelLarge = Base.labelLarge.copy(fontWeight = FontWeight.SemiBold, letterSpacing = 0.2.sp),
)

@Composable
fun AxioSozoTheme(darkTheme: Boolean = isSystemInDarkTheme(), content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = if (darkTheme) DarkColors else LightColors,
        typography = AppTypography,
        content = content,
    )
}
