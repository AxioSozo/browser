package com.axiosozo.preview.mobile.ui

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.platform.SoftwareKeyboardController
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.axiosozo.preview.mobile.R
import com.axiosozo.preview.mobile.pairing.CodeCheck
import com.axiosozo.preview.mobile.pairing.DemoPairing

/**
 * Native (platform window) dialog asking for the demo code. Wrong or empty codes
 * show an inline message and keep the dialog open for another try; the correct
 * code hides the keyboard and hands control back via [onPaired].
 */
@Composable
fun PairDialog(
    onSubmit: (String) -> CodeCheck,
    onPaired: () -> Unit,
    onDismiss: () -> Unit,
) {
    var code by remember { mutableStateOf("") }
    var problem by remember { mutableStateOf<CodeCheck?>(null) }
    val focusRequester = remember { FocusRequester() }

    // The dialog has its own window, so each slot passes in the keyboard
    // controller read from inside it.
    fun submit(keyboard: SoftwareKeyboardController?) {
        when (val result = onSubmit(code)) {
            CodeCheck.Accepted -> {
                keyboard?.hide()
                onPaired()
            }
            CodeCheck.Empty -> problem = result
            CodeCheck.Rejected -> {
                problem = result
                code = ""
            }
        }
    }

    fun dismiss(keyboard: SoftwareKeyboardController?) {
        keyboard?.hide()
        onDismiss()
    }

    val errorText = when (problem) {
        CodeCheck.Empty -> stringResource(R.string.dialog_error_empty)
        CodeCheck.Rejected -> stringResource(R.string.dialog_error_invalid)
        else -> null
    }
    val dialogSurface = MaterialTheme.colorScheme.surfaceContainerHigh

    AlertDialog(
        onDismissRequest = { dismiss(null) },
        icon = { LeafMark(Modifier.size(34.dp), cutColor = dialogSurface) },
        title = { Text(stringResource(R.string.dialog_title)) },
        text = {
            val keyboard = LocalSoftwareKeyboardController.current
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Text(
                    text = stringResource(R.string.dialog_body),
                    style = MaterialTheme.typography.bodyMedium,
                )
                Spacer(Modifier.height(20.dp))
                OutlinedTextField(
                    value = code,
                    onValueChange = {
                        code = DemoPairing.sanitize(it)
                        problem = null
                    },
                    modifier = Modifier
                        .fillMaxWidth()
                        .focusRequester(focusRequester),
                    label = { Text(stringResource(R.string.dialog_field_label)) },
                    placeholder = { Text(stringResource(R.string.dialog_field_placeholder)) },
                    singleLine = true,
                    isError = errorText != null,
                    textStyle = MaterialTheme.typography.titleLarge.copy(letterSpacing = 4.sp),
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Number,
                        imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(onDone = { submit(keyboard) }),
                    supportingText = {
                        Column {
                            if (errorText != null) {
                                Text(
                                    text = errorText,
                                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Assertive },
                                )
                            }
                            Text(
                                text = stringResource(R.string.dialog_hint, DemoPairing.DEMO_CODE),
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    },
                )
                // Runs inside the dialog window's composition, after the field is attached.
                LaunchedEffect(Unit) {
                    focusRequester.requestFocus()
                    keyboard?.show()
                }
            }
        },
        confirmButton = {
            val keyboard = LocalSoftwareKeyboardController.current
            Button(onClick = { submit(keyboard) }) { Text(stringResource(R.string.action_pair)) }
        },
        dismissButton = {
            val keyboard = LocalSoftwareKeyboardController.current
            TextButton(onClick = { dismiss(keyboard) }) { Text(stringResource(R.string.action_cancel)) }
        },
        containerColor = dialogSurface,
    )
}
