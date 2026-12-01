/* Xtensa emits indexed jump tables in .rodata.<function>, separately from
 * the .Lswitch.table data already handled by esp-hal's linker script. */
*(.rodata.*usb_interface_reader_task*4poll*)
*(.rodata.*mirror_uart_task*4poll*)
*(.rodata.*injection_task*4poll*)
*(.rodata.*usb_interrupt_handler*)
*(.rodata.*embassy_usb_synopsys_otg*request_in*)
*(.rodata.*esp_hal*uart*read_async*)
*(.rodata.*decode_standard_input_frame*)
*(.rodata.*embassy_executor*raw5waker6VTABLE*)
*(.rodata.*hidshift_device*3run*)
*(.rodata.*DynamicUsb*4poll*)
